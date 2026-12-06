use super::*;
use bcsp_catalog::{TargetDiscoveryAccumulator, TargetDiscoveryContent, TargetDiscoverySummary};
use bcsp_operational_storage::{CatalogCounts, CatalogRead};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct WindowOpenState {
    pub version: u64,
    pub lkg: Option<bcsp_contracts::TraceId>,
    pub observation: u64,
    pub attempt: u64,
    pub failure: Option<u64>,
}

impl WindowOpenState {
    pub(super) fn read(
        storage: &OperationalStorage,
        key: &TermCampusKey,
    ) -> Result<Self, PreparedServingError> {
        Ok(storage
            .open_batch_state(key)?
            .map_or_else(Self::default, |batch| Self {
                version: batch.current_catalog_content_version,
                lkg: batch.lkg_attempt_id,
                observation: batch.last_observation_sequence,
                attempt: batch.last_attempt_sequence,
                failure: batch.last_failure_attempt_sequence,
            }))
    }

    pub(super) fn active_stamp(&self) -> Option<(CatalogContentVersion, u64, u64, Option<u64>)> {
        Some((
            self.version.try_into().ok()?,
            self.observation,
            self.attempt,
            self.failure,
        ))
    }
}

#[derive(Clone)]
pub(super) struct CachedContent {
    pub content: Arc<TargetDiscoveryContent>,
    layout: Arc<SummaryLayout>,
    counts: CatalogCounts,
    derivation: Option<u32>,
    pub(super) publication: bcsp_operational_storage::RefreshObservation,
    pub bytes: u64,
}

pub(super) fn cache_entry_bytes(
    key: &TermCampusKey,
    publication: &bcsp_operational_storage::RefreshObservation,
) -> u64 {
    key_bytes(key)
        + size_of::<CachedContent>() as u64
        + publication.started_at.capacity() as u64
        + key_bytes(&publication.target)
        + [
            &publication.completed_at,
            &publication.source_content_sha256,
            &publication.semantic_sha256,
            &publication.error_stage,
            &publication.error_code,
            &publication.diagnostic_token,
        ]
        .into_iter()
        .flatten()
        .map(|s| s.capacity() as u64)
        .sum::<u64>()
}

// Sizing a cache miss uses the same evidence merge as the Catalog projection. Replace
// variable-length labels with their escaped size and content digest while determining
// conflicts. No full label is copied into either the cache or the response during this pass.
struct SummaryLayout {
    subject_labels: Vec<(bcsp_contracts::CatalogSubjectCode, u64, u64)>,
    options_wire: u64,
}
impl SummaryLayout {
    fn measure(
        read: &CatalogRead<'_>,
        key: &TermCampusKey,
        version: CatalogContentVersion,
        publication: &bcsp_operational_storage::RefreshObservation,
        reserve: &impl Fn(u64) -> Result<(), PreparedServingError>,
    ) -> Result<(Self, u64), PreparedServingError> {
        use serde_json::{Map, Value};
        fn marker(s: &str) -> Result<Value, PreparedServingError> {
            if s.len() <= 80 {
                return Ok(Value::String(format!("={s}")));
            }
            Ok(Value::String(format!(
                "#{:016x}{:016x}{}",
                serialized_bytes(&s)?,
                s.len(),
                bcsp_rutgers_client::sha256_hex(s.as_bytes())
            )))
        }
        fn atom(v: &Value, label: bool, trim: bool) -> Result<Value, PreparedServingError> {
            Ok(match v {
                Value::String(text) => {
                    let s = if trim { text.trim() } else { text.as_str() };
                    if label && (!trim || !s.is_empty()) {
                        marker(s)?
                    } else if s.len() <= 256 {
                        Value::String(s.to_owned())
                    } else {
                        Value::String(String::new())
                    }
                }
                Value::Null => Value::Null,
                _ => Value::Bool(false),
            })
        }
        // Every distinct valid code survives conflict resolution at least as a key and
        // one knowledge record. Reserve this minimum while collecting sizing metadata.
        let min_label = [
            bcsp_contracts::CatalogFieldKnowledge::<&str>::absent(),
            bcsp_contracts::CatalogFieldKnowledge::explicit_null(),
            bcsp_contracts::CatalogFieldKnowledge::unknown(
                bcsp_contracts::CatalogUnknownReason::Malformed,
            ),
            bcsp_contracts::CatalogFieldKnowledge::unknown(
                bcsp_contracts::CatalogUnknownReason::ConflictingEvidence,
            ),
            bcsp_contracts::CatalogFieldKnowledge::present(""),
        ]
        .iter()
        .map(serialized_bytes)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .min()
        .unwrap();
        let mut subject_codes = BTreeSet::<String>::new();
        let mut core_codes = BTreeSet::<String>::new();
        let mut minimum = 0;
        let mut account = |seen: &mut BTreeSet<String>,
                           code: &str,
                           copies: u64|
         -> Result<(), PreparedServingError> {
            if !seen.contains(code) {
                minimum += 4 * copies * (serialized_bytes(&code)? + min_label);
                reserve(minimum)?;
                seen.insert(code.to_owned());
            }
            Ok(())
        };
        fn valid_core(v: &Value) -> Option<&str> {
            let valid =
                |s: &&str| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
            [
                v.as_str(),
                v.get("coreCode").and_then(Value::as_str),
                v.get("code").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(valid)
        }
        let mut plan = TargetDiscoveryAccumulator::new(key.clone());
        read.visit_discovery_variants(key, version.get(), |variant, subject, facts| {
            let mut fields = Map::new();
            for (name, label) in [("subject", false), ("subjectDescription", true)] {
                if let Some(v) = facts.get(name) {
                    fields.insert(name.into(), atom(v, label, false)?);
                }
            }
            if let Some(subject) = subject {
                account(&mut subject_codes, subject, 1)?;
            }
            plan.observe(variant, subject, &Value::Object(fields))?;
            // One malformed Core entry discards the array. After checking that invariant
            // the evidence merge is independent per entry and needs no second large array.
            if let Some(items) = facts.get("coreCodes").and_then(Value::as_array)
                && items.iter().all(|v| valid_core(v).is_some())
            {
                for item in items {
                    let code = valid_core(item).unwrap();
                    account(&mut core_codes, code, 2)?;
                    let mut entry = Map::new();
                    entry.insert("code".into(), Value::String(code.to_owned()));
                    for name in ["coreCodeDescription", "description"] {
                        if let Some(v) = item.get(name) {
                            entry.insert(name.into(), atom(v, true, true)?);
                        }
                    }
                    plan.observe(variant, None, &serde_json::json!({"coreCodes":[entry]}))?;
                }
            }
            Ok::<_, PreparedServingError>(())
        })?;
        drop(subject_codes);
        drop(core_codes);
        let compact = plan.finish();
        let bound = compact.bind(version, publication)?;
        let mut wire = serialized_bytes(&compact)?;
        let mut options_wire = serialized_bytes(&bound.core_dictionary.options)?;
        fn replace_label(
            field: &bcsp_contracts::CatalogFieldKnowledge<String>,
            size: &mut u64,
        ) -> Result<(u64, u64), PreparedServingError> {
            let mut bytes = serialized_bytes(field)?;
            let mut heap = 0;
            if let Some(token) = crate::query_service::known_value(field) {
                let compact = serialized_bytes(token)?;
                let actual = if let Some(small) = token.strip_prefix('=') {
                    heap = small.len() as u64;
                    serialized_bytes(&small)?
                } else {
                    heap = u64::from_str_radix(&token[17..33], 16)
                        .expect("encoded discovery label length");
                    u64::from_str_radix(&token[1..17], 16)
                        .expect("internally encoded discovery label size")
                };
                *size = *size - compact + actual;
                bytes = bytes - compact + actual;
            }
            Ok((bytes, heap))
        }
        let mut subject_labels = Vec::with_capacity(bound.subjects.len());
        for s in bound.subjects {
            let (bytes, heap) = replace_label(&s.label, &mut wire)?;
            subject_labels.push((s.code, bytes, heap));
        }
        for o in &bound.core_dictionary.options {
            replace_label(&o.description, &mut wire)?;
            replace_label(&o.description, &mut options_wire)?;
        }
        let layout = Self {
            subject_labels,
            options_wire,
        };
        let bytes = layout.retained_bytes(wire);
        Ok((layout, bytes))
    }
    fn retained_bytes(&self, wire: u64) -> u64 {
        wire.saturating_mul(4)
            + size_of::<TargetDiscoveryContent>() as u64
            + arc_header_bytes()
            + size_of::<Self>() as u64
            + arc_header_bytes()
            + self
                .subject_labels
                .iter()
                .map(|(c, _, _)| {
                    size_of::<(bcsp_contracts::CatalogSubjectCode, u64, u64)>() as u64
                        + c.as_str().len() as u64
                })
                .sum::<u64>()
    }
}

struct SummarySource {
    cached: Option<CachedContent>,
    counts: CatalogCounts,
    version: CatalogContentVersion,
    publication: bcsp_operational_storage::RefreshObservation,
}
impl SummarySource {
    fn new(
        key: &TermCampusKey,
        version: u64,
        counts: CatalogCounts,
        publication: &bcsp_operational_storage::RefreshObservation,
        cached: Option<&CachedContent>,
    ) -> Result<Self, PreparedServingError> {
        let version = version
            .try_into()
            .map_err(|_| StorageError::CatalogTargetNotPublished)?;
        TargetDiscoveryAccumulator::new(key.clone())
            .finish()
            .bind(version, publication)?;
        Ok(Self {
            cached: cached.cloned(),
            counts,
            version,
            publication: publication.clone(),
        })
    }
}

struct PlannedSummary {
    existing: Option<Arc<TargetDiscoveryContent>>,
    layout: Arc<SummaryLayout>,
    bytes: u64,
    counts: CatalogCounts,
    version: CatalogContentVersion,
    publication: bcsp_operational_storage::RefreshObservation,
}
impl PlannedSummary {
    fn measure(
        read: &CatalogRead<'_>,
        key: &TermCampusKey,
        source: SummarySource,
        reserve: impl Fn(u64) -> Result<(), PreparedServingError>,
    ) -> Result<Self, PreparedServingError> {
        let SummarySource {
            cached,
            version,
            counts,
            publication,
        } = source;
        let (existing, layout, bytes) = if let Some(c) = cached {
            (Some(c.content), c.layout, c.bytes)
        } else {
            let (layout, bytes) =
                SummaryLayout::measure(read, key, version, &publication, &reserve)?;
            (None, Arc::new(layout), bytes)
        };
        Ok(Self {
            existing,
            layout,
            bytes,
            version,
            counts,
            publication,
        })
    }
    fn bind(
        self,
        read: &CatalogRead<'_>,
        key: &TermCampusKey,
        derivation: Option<u32>,
    ) -> Result<(CachedContent, TargetDiscoverySummary), PreparedServingError> {
        let content = if let Some(c) = self.existing {
            c
        } else {
            #[cfg(test)]
            BEFORE_SUMMARY.with(|hook| {
                if let Some((target, check)) = hook.take() {
                    if target == *key {
                        check();
                    } else {
                        hook.set(Some((target, check)));
                    }
                }
            });
            let mut a = TargetDiscoveryAccumulator::new(key.clone());
            read.visit_discovery_variants(key, self.version.get(), |v, s, f| {
                a.observe(v, s, f).map_err(PreparedServingError::from)
            })?;
            let materialized = a.finish();
            if self.layout.retained_bytes(serialized_bytes(&materialized)?) != self.bytes {
                return Err(StorageError::InconsistentPublishedVersion {
                    entity_kind: "discovery summary",
                }
                .into());
            }
            Arc::new(materialized)
        };
        #[cfg(test)]
        BOUND_TARGETS.with(|calls| calls.borrow_mut().push(key.clone()));
        let summary = content.bind(self.version, &self.publication)?;
        Ok((
            CachedContent {
                content,
                counts: self.counts,
                derivation,
                layout: self.layout,
                bytes: self.bytes,
                publication: self.publication,
            },
            summary,
        ))
    }
}

// The selector projector validates identities and presence envelopes. Hold the owned
// display strings separately so the projection can be sized before copying repeated term labels.
#[derive(Default)]
struct SelectorLabels {
    terms: BTreeMap<TermId, String>,
    campuses: BTreeMap<TermCampusKey, String>,
    subjects: BTreeMap<(TermCampusKey, String), String>,
}
impl SelectorLabels {
    fn take(published: &mut bcsp_operational_storage::PublishedDiscoverySnapshot) -> Self {
        fn take(facts: &mut serde_json::Value, name: &str) -> Option<String> {
            match facts.get_mut(name)?.get_mut("value")? {
                serde_json::Value::String(v) => Some(std::mem::take(v)),
                _ => None,
            }
        }
        let rows = &mut published.snapshot;
        Self {
            terms: rows
                .terms
                .iter_mut()
                .filter_map(|x| Some((x.term_id.clone(), take(&mut x.canonical_facts, "display")?)))
                .collect(),
            campuses: rows
                .campuses
                .iter_mut()
                .filter_map(|x| {
                    Some((
                        x.target.clone(),
                        take(&mut x.canonical_facts, "campusDisplay")?,
                    ))
                })
                .collect(),
            subjects: rows
                .subjects
                .iter_mut()
                .filter_map(|x| {
                    Some((
                        (
                            TermCampusKey::new(x.term_id.clone(), x.campus_code.clone()),
                            x.subject_code.clone(),
                        ),
                        take(&mut x.canonical_facts, "display")?,
                    ))
                })
                .collect(),
        }
    }
    fn retained_text_bytes(&self) -> u64 {
        self.terms
            .values()
            .chain(self.campuses.values())
            .chain(self.subjects.values())
            .map(|text| text.capacity() as u64)
            .sum()
    }

    fn additional(
        &self,
        discovery: &CatalogDiscoveryResponseV1,
    ) -> Result<u64, PreparedServingError> {
        let mut n = 0;
        for target in &discovery.targets {
            for text in [
                self.terms.get(target.key.term()),
                self.campuses.get(&target.key),
            ]
            .into_iter()
            .flatten()
            {
                n += serialized_bytes(text)? - 2;
            }
        }
        for s in &discovery.subjects {
            if let Some(v) = self
                .subjects
                .get(&(s.target.clone(), s.code.as_str().to_owned()))
            {
                n += serialized_bytes(v)? - 2;
            }
        }
        Ok(n)
    }
    fn matches(
        &self,
        selector: &CatalogDiscoveryResponseV1,
        old: &CatalogDiscoveryResponseV1,
    ) -> bool {
        type Label = bcsp_contracts::CatalogFieldKnowledge<String>;
        let same = |current: &Label, previous: &Label, text: Option<&String>| match text {
            Some(text) => crate::query_service::known_value(previous) == Some(text),
            None => current == previous,
        };
        let old_subjects = || {
            old.subjects
                .iter()
                .filter(|s| matches!(s.provenance, CatalogSubjectProvenanceV1::Discovery { .. }))
        };
        selector.status == old.status
            && selector.sources == old.sources
            && selector.targets.len() == old.targets.len()
            && selector.targets.iter().zip(&old.targets).all(|(n, o)| {
                n.key == o.key
                    && n.provenance == o.provenance
                    && same(&n.term_label, &o.term_label, self.terms.get(n.key.term()))
                    && same(&n.campus_label, &o.campus_label, self.campuses.get(&n.key))
            })
            && selector.subjects.len() == old_subjects().count()
            && selector.subjects.iter().zip(old_subjects()).all(|(n, o)| {
                n.code == o.code
                    && n.target == o.target
                    && n.provenance == o.provenance
                    && same(
                        &n.label,
                        &o.label,
                        self.subjects
                            .get(&(n.target.clone(), n.code.as_str().to_owned())),
                    )
            })
    }
    fn restore(mut self, discovery: &mut CatalogDiscoveryResponseV1) {
        use bcsp_contracts::CatalogFieldKnowledge;
        let mut targets = discovery.targets.as_mut_slice();
        while let Some((t, rest)) = targets.split_first_mut() {
            let term = t.key.term();
            let text = if rest.iter().any(|next| next.key.term() == term) {
                self.terms.get(term).cloned()
            } else {
                self.terms.remove(term)
            };
            if let Some(v) = text {
                t.term_label = CatalogFieldKnowledge::present(v);
            }
            targets = rest;
            if let Some(v) = self.campuses.remove(&t.key) {
                t.campus_label = CatalogFieldKnowledge::present(v);
            }
        }
        for s in &mut discovery.subjects {
            if matches!(s.provenance, CatalogSubjectProvenanceV1::Discovery { .. })
                && let Some(v) = self
                    .subjects
                    .remove(&(s.target.clone(), s.code.as_str().to_owned()))
            {
                s.label = CatalogFieldKnowledge::present(v);
            }
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct HeavyFailureSourceStamp {
    pub probe_pending: bool,
    pub catalog: Option<FoundationCatalogGeneration>,
    pub open: Option<(FoundationCatalogGeneration, WindowOpenState)>,
}

#[derive(Clone, Copy)]
pub(super) enum HeavyComponent {
    Catalog,
    Open,
}

type CacheMap = BTreeMap<TermCampusKey, CachedContent>;
#[derive(Clone, Default)]
pub(super) struct WindowCache(Arc<CacheMap>);
impl Deref for WindowCache {
    type Target = CacheMap;
    fn deref(&self) -> &CacheMap {
        &self.0
    }
}
impl std::ops::DerefMut for WindowCache {
    fn deref_mut(&mut self) -> &mut CacheMap {
        Arc::make_mut(&mut self.0)
    }
}
impl WindowCache {
    pub(super) fn map_bytes(&self) -> u64 {
        arc_header_bytes()
            + size_of::<CacheMap>() as u64
            + self
                .iter()
                .map(|(k, c)| cache_entry_bytes(k, &c.publication))
                .sum::<u64>()
    }
    pub(super) fn identity(&self) -> *const CacheMap {
        Arc::as_ptr(&self.0)
    }
}

// The retry record owns reusable allocations. Selector, source and Open metadata are
// reread from the pinned database when an exclusive replacement starts.
pub(super) struct WindowCheckpoint {
    pub cache: WindowCache,
    pub heavy_failures: BTreeMap<TermCampusKey, HeavyFailureSourceStamp>,
    pub capacity_targets: BTreeSet<TermCampusKey>,
    pub fts_failed_targets: BTreeSet<TermCampusKey>,
    pub fts_failed: bool,
    pub incomplete_ranking: bool,
}

#[derive(Clone)]
pub(super) struct PreparedWindowDiscovery {
    pub discovery: CatalogDiscoveryResponseV1,
    pub discovered_targets: BTreeSet<TermCampusKey>,
    pub source: FoundationSourceGeneration,
    pub cache: WindowCache,
    pub bytes: u64,
}

#[derive(Clone)]
pub(super) struct PreparedWindowIndex {
    pub current_term: TermId,
    pub payload: Arc<PreparedWindowDiscovery>,
    pub rebuilding_discovery: bool,
    pub open: BTreeMap<TermCampusKey, WindowOpenState>,
    pub capacity_targets: BTreeSet<TermCampusKey>,
    pub unavailable_targets: BTreeSet<TermCampusKey>,
    pub fts_failed_targets: BTreeSet<TermCampusKey>,
    pub fts_failed: bool,
    pub incomplete_ranking: bool,
    pub heavy_failures: BTreeMap<TermCampusKey, HeavyFailureSourceStamp>,
    pub bytes: u64,
}

impl PreparedWindowDiscovery {
    fn prune(&mut self, masked: impl Fn(&TermCampusKey) -> bool) {
        self.discovery.targets.retain(|t| !masked(&t.key));
        self.discovery.targets.shrink_to_fit();
        self.discovery.subjects.retain(|s| !masked(&s.target));
        self.discovery.subjects.shrink_to_fit();
        self.discovery
            .core_code_dictionaries
            .retain(|d| !masked(&d.target));
        self.discovery.core_code_dictionaries.shrink_to_fit();
        self.discovery.sources.shrink_to_fit();
        for d in &mut self.discovery.core_code_dictionaries {
            d.options.shrink_to_fit();
        }
        self.cache.retain(|k, _| !masked(k));
    }
}

pub(super) struct WindowMask {
    pub window: PreparedWindowIndex,
    pub changes_payload: bool,
    payload_bytes: u64,
}

impl Deref for PreparedWindowIndex {
    type Target = PreparedWindowDiscovery;
    fn deref(&self) -> &Self::Target {
        &self.payload
    }
}

impl WindowCheckpoint {
    pub(super) fn take(
        mut current: Arc<PreparedWindowIndex>,
    ) -> Result<Self, Arc<PreparedWindowIndex>> {
        if Arc::get_mut(&mut current)
            .and_then(|w| Arc::get_mut(&mut w.payload))
            .is_none()
        {
            return Err(current);
        }
        let window = Arc::try_unwrap(current)?;
        let PreparedWindowIndex {
            payload,
            heavy_failures,
            capacity_targets,
            fts_failed_targets,
            fts_failed,
            incomplete_ranking,
            ..
        } = window;
        // The checkpoint payload contains only retry metadata and reusable summaries.
        Ok(Self {
            cache: payload.cache.clone(),
            heavy_failures,
            capacity_targets,
            fts_failed_targets,
            fts_failed,
            incomplete_ranking,
        })
    }
    pub(super) fn recover(&mut self, current: Arc<PreparedWindowIndex>) {
        let window = Arc::try_unwrap(current).unwrap_or_else(|w| (*w).clone());
        self.cache = window.payload.cache.clone();
        self.heavy_failures = window.heavy_failures;
        self.capacity_targets = window.capacity_targets;
        self.fts_failed_targets = window.fts_failed_targets;
        self.fts_failed = window.fts_failed;
        self.incomplete_ranking = window.incomplete_ranking;
    }
}
struct RecoveryTransfer<'a> {
    checkpoint: Option<&'a mut WindowCheckpoint>,
    window: &'a mut PreparedWindowIndex,
}
impl Drop for RecoveryTransfer<'_> {
    fn drop(&mut self) {
        if let Some(cp) = self.checkpoint.take() {
            cp.cache = self.window.payload.cache.clone();
            cp.heavy_failures = std::mem::take(&mut self.window.heavy_failures);
            cp.capacity_targets = std::mem::take(&mut self.window.capacity_targets);
            cp.fts_failed_targets = std::mem::take(&mut self.window.fts_failed_targets);
        }
    }
}

impl PreparedWindowIndex {
    pub(super) fn read(
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
        previous: Option<&Self>,
        isolate: bool,
        cancellation: Option<&PreparedRebuildCancellation>,
    ) -> Result<Self, PreparedServingError> {
        Self::read_scoped(storage, now, previous, isolate, cancellation, None, None)
    }

    pub(super) fn read_scoped(
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
        previous: Option<&Self>,
        isolate: bool,
        cancellation: Option<&PreparedRebuildCancellation>,
        affected: Option<&BTreeSet<TermCampusKey>>,
        verify_heavy: Option<&BTreeSet<TermCampusKey>>,
    ) -> Result<Self, PreparedServingError> {
        Self::read_reserved(
            storage,
            now,
            previous,
            isolate,
            cancellation,
            affected,
            verify_heavy,
            &DirectoryReservation::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn read_reserved(
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
        previous: Option<&Self>,
        isolate: bool,
        cancellation: Option<&PreparedRebuildCancellation>,
        affected: Option<&BTreeSet<TermCampusKey>>,
        verify_heavy: Option<&BTreeSet<TermCampusKey>>,
        reservation: &DirectoryReservation,
    ) -> Result<Self, PreparedServingError> {
        Self::read_inner(
            storage,
            now,
            previous,
            isolate,
            cancellation,
            affected,
            verify_heavy,
            reservation,
            None,
        )
    }

    pub(super) fn read_checkpoint(
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
        isolate: bool,
        cancellation: Option<&PreparedRebuildCancellation>,
        reservation: &DirectoryReservation,
        checkpoint: &mut WindowCheckpoint,
    ) -> Result<Self, PreparedServingError> {
        Self::read_inner(
            storage,
            now,
            None,
            isolate,
            cancellation,
            None,
            None,
            reservation,
            Some(checkpoint),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn read_inner(
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
        previous: Option<&Self>,
        isolate: bool,
        cancellation: Option<&PreparedRebuildCancellation>,
        affected: Option<&BTreeSet<TermCampusKey>>,
        verify_heavy: Option<&BTreeSet<TermCampusKey>>,
        reservation: &DirectoryReservation,
        mut checkpoint: Option<&mut WindowCheckpoint>,
    ) -> Result<Self, PreparedServingError> {
        let calendar = RutgersTermWindow::at(now, RutgersTermWindowScope::Local)?;
        let allowed: BTreeSet<_> = calendar
            .visible_terms()
            .iter()
            .flat_map(|entry| product_target_keys(entry.term()))
            .collect();
        let mut reused = BTreeSet::new();
        let mut window = storage.with_catalog_read(|read| {
            let mut published = read.discovery()?;
            let mut labels = SelectorLabels::take(&mut published);
            let mut discovery = to_catalog_discovery_response_v1(&published, &[], now)?;
            drop(published.snapshot);
            drop(published.sources);
            discovery.targets.retain(|t| allowed.contains(&t.key));
            discovery.targets.shrink_to_fit();
            let discovered_targets: BTreeSet<_> =
                discovery.targets.iter().map(|t| t.key.clone()).collect();
            let mut targets = BTreeMap::new();
            let mut plans = BTreeMap::new();
            let mut unavailable_targets = BTreeSet::new();
            for key in &allowed {
                check_prepared_rebuild_cancellation(cancellation)?;
                let old = previous.filter(|old| {
                    affected.is_some_and(|scope| !scope.contains(key))
                        && calendar.current_term() == &old.current_term
                        && !verify_heavy.is_some_and(|keys| keys.contains(key))
                        && !old.unavailable_targets.contains(key)
                        && old.source.targets.get(key).is_some_and(|g| {
                            !g.ready
                                || !discovered_targets.contains(key)
                                || old.cache.contains_key(key)
                        })
                });
                let summary = if let Some(old) = old {
                    let generation = &old.source.targets[key];
                    targets.insert(key.clone(), generation.clone());
                    reused.insert(key.clone());
                    if generation.ready && discovered_targets.contains(key) {
                        let cached = &old.cache[key];
                        Some(SummarySource::new(
                            key,
                            generation.catalog_content_version,
                            cached.counts,
                            &cached.publication,
                            Some(cached),
                        )?)
                    } else {
                        None
                    }
                } else {
                    let Some(state) = local_target_result(
                        read.state(key).map_err(Into::into),
                        key,
                        isolate,
                        &mut unavailable_targets,
                    )?
                    else {
                        continue;
                    };
                    let generation = Self::generation(&state);
                    let result = (|| {
                        let summary = if state.complete.ready {
                            let catalog = state
                                .catalog
                                .as_ref()
                                .ok_or(StorageError::CatalogTargetNotPublished)?;
                            let publication = catalog.last_published.as_ref().ok_or(
                                StorageError::MissingPublishedObservation {
                                    scope: "directory Catalog",
                                },
                            )?;
                            let cached = previous
                                .filter(|w| {
                                    w.source
                                        .targets
                                        .get(key)
                                        .is_some_and(|g| g.same_content(&generation))
                                })
                                .and_then(|w| w.cache.get(key))
                                .or_else(|| {
                                    checkpoint.as_deref()?.cache.get(key).filter(|c| {
                                        c.derivation == generation.derivation_version
                                            && c.publication.resulting_content_version
                                                == Some(generation.catalog_content_version)
                                            && c.publication.semantic_sha256
                                                == generation.accepted_semantic_sha256
                                    })
                                })
                                .filter(|c| c.counts == catalog.counts);
                            let verified = cached.is_some()
                                && affected.is_some_and(|keys| !keys.contains(key))
                                && previous.is_some_and(|w| {
                                    !w.unavailable_targets.contains(key)
                                        && w.source.targets.get(key) == Some(&generation)
                                });
                            if !verified {
                                #[cfg(test)]
                                VERIFIED_TARGETS.with(|keys| keys.borrow_mut().push(key.clone()));
                                read.verify_publication(key, &state)?;
                            }
                            let blocked = checkpoint.as_deref().is_some_and(|p| {
                                p.fts_failed_targets.contains(key)
                                    || (p.heavy_failures.contains_key(key)
                                        && !p.capacity_targets.contains(key))
                            });
                            if discovered_targets.contains(key) && !blocked {
                                Some(SummarySource::new(
                                    key,
                                    catalog.current_content_version,
                                    catalog.counts,
                                    publication,
                                    cached,
                                )?)
                            } else {
                                bcsp_catalog::to_catalog_refresh_observation_v1(publication)?;
                                None
                            }
                        } else {
                            None
                        };
                        Ok(summary)
                    })();
                    targets.insert(key.clone(), generation);
                    local_target_result(result, key, isolate, &mut unavailable_targets)?.flatten()
                };
                if let Some(plan) = summary {
                    plans.insert(key.clone(), plan);
                }
            }
            if let Some(cp) = checkpoint.as_deref() {
                unavailable_targets.extend(
                    cp.fts_failed_targets
                        .iter()
                        .chain(cp.heavy_failures.keys())
                        .filter(|k| allowed.contains(*k))
                        .cloned(),
                );
                discovery.targets.retain(|t| {
                    !unavailable_targets.contains(&t.key) || cp.capacity_targets.contains(&t.key)
                });
                discovery.targets.shrink_to_fit();
            }
            discovery.subjects.retain(|s| plans.contains_key(&s.target));
            discovery.subjects.shrink_to_fit();
            #[cfg(test)]
            SIZE_DISCOVERY.with(|slot| {
                if let Some((_, extra, _)) = slot.borrow().as_ref()
                    && *extra != 0
                {
                    let hash = published
                        .state
                        .semantic_sha256
                        .as_mut()
                        .expect("selector fixture has a digest");
                    hash.reserve_exact(hash.capacity() - hash.len() + extra);
                }
            });
            let source = FoundationSourceGeneration {
                scope: RutgersTermWindowScope::Local,
                discovery: published.state,
                targets,
            };
            if let Some(old) = previous.filter(|old| {
                !old.rebuilding_discovery
                    && old.current_term == *calendar.current_term()
                    && source == old.source
                    && discovered_targets == old.discovered_targets
                    && unavailable_targets == old.unavailable_targets
                    && labels.matches(&discovery, &old.discovery)
                    && plans.len() == old.cache.len()
                    && plans.iter().all(|(k, p)| {
                        p.cached
                            .as_ref()
                            .zip(old.cache.get(k))
                            .is_some_and(|(c, old)| Arc::ptr_eq(&c.content, &old.content))
                    })
            }) {
                return Ok(Self {
                    current_term: calendar.current_term().clone(),
                    payload: old.payload.clone(),
                    open: BTreeMap::new(),
                    unavailable_targets,
                    capacity_targets: BTreeSet::new(),
                    heavy_failures: BTreeMap::new(),
                    fts_failed_targets: old.fts_failed_targets.clone(),
                    fts_failed: old.fts_failed,
                    incomplete_ranking: old.incomplete_ranking,
                    rebuilding_discovery: false,
                    bytes: 0,
                });
            }
            let detached_reservation;
            let reservation = if let Some(cp) = checkpoint.as_deref_mut() {
                cp.cache.retain(|k, c| {
                    plans
                        .get(k)
                        .and_then(|p| p.cached.as_ref())
                        .is_some_and(|v| Arc::ptr_eq(&v.content, &c.content))
                });
                detached_reservation = reservation.with_cache(&cp.cache);
                &detached_reservation
            } else {
                reservation
            };
            let selector_keys: BTreeSet<_> = discovery
                .subjects
                .iter()
                .filter(|s| matches!(s.provenance, CatalogSubjectProvenanceV1::Discovery { .. }))
                .map(|s| (&s.target, s.code.as_str()))
                .collect();
            let mut subject_count = selector_keys.len();
            let mut shared = (0, 0);
            labels
                .terms
                .retain(|term, _| discovery.targets.iter().any(|row| row.key.term() == term));
            labels
                .campuses
                .retain(|key, _| discovery.targets.iter().any(|t| &t.key == key));
            labels
                .subjects
                .retain(|(key, code), _| selector_keys.contains(&(key, code.as_str())));
            let selector_labels = 4 * labels.additional(&discovery)?;
            let source_label_bytes = labels.retained_text_bytes();
            let open_bytes = source
                .targets
                .keys()
                .map(|k| key_bytes(k) + size_of::<WindowOpenState>() as u64)
                .sum::<u64>();
            let mut bytes = arc_header_bytes()
                + size_of::<CacheMap>() as u64
                + directory_metadata_bytes(&discovery, &source)?
                + selector_labels
                + (size_of::<Self>() + size_of::<PreparedWindowDiscovery>()) as u64
                + 2 * arc_header_bytes()
                + calendar.current_term().as_str().len() as u64
                + discovered_targets
                    .iter()
                    .chain(&unavailable_targets)
                    .map(key_bytes)
                    .sum::<u64>()
                + open_bytes;
            let discard: BTreeSet<_> = previous
                .into_iter()
                .flat_map(|old| old.cache.iter())
                .filter(|(k, c)| {
                    plans
                        .get(*k)
                        .and_then(|p| p.cached.as_ref())
                        .is_none_or(|next| !Arc::ptr_eq(&next.content, &c.content))
                })
                .map(|(k, _)| k.clone())
                .collect();
            #[cfg(not(test))]
            let selector_spare = 0;
            #[cfg(test)]
            let selector_spare = SIZE_DISCOVERY.with(|s| {
                s.borrow().as_ref().map_or(0, |(slots, _, _)| {
                    (discovery.targets.len() + slots).saturating_sub(discovery.targets.capacity())
                        as u64
                        * size_of::<bcsp_contracts::CatalogTargetV1>() as u64
                })
            });
            bytes += selector_spare;
            // These final allocations are made only after the last bound summary is dropped.
            let deferred = selector_spare
                + open_bytes
                + (size_of::<Self>() + size_of::<PreparedWindowDiscovery>()) as u64
                + 2 * arc_header_bytes();
            reservation.check(bytes, shared, || discard.clone())?;
            let mut prepared = Vec::with_capacity(plans.len());
            for (i, (key, source)) in plans.into_iter().enumerate() {
                check_prepared_rebuild_cancellation(cancellation)?;
                let size = PlannedSummary::measure(read, &key, source, |partial| {
                    reservation.check(bytes + partial, shared, || discard.clone())
                });
                let Some(plan) =
                    local_target_result(size, &key, isolate, &mut unavailable_targets)?
                else {
                    continue;
                };
                let header = TargetDiscoveryAccumulator::new(key.clone())
                    .finish()
                    .bind(plan.version, &plan.publication)?
                    .core_dictionary;
                let mut incoming =
                    serialized_bytes(&header)? + plan.layout.options_wire - 2 + u64::from(i != 0);
                let mut bind_scratch = size_of::<TargetDiscoverySummary>() as u64
                    + plan.layout.subject_labels.len() as u64
                        * size_of::<bcsp_contracts::CatalogSubjectV1>() as u64;
                for (code, label_bytes, heap_bytes) in &plan.layout.subject_labels {
                    if selector_keys.contains(&(&key, code.as_str())) {
                        // bind clones the target, code, provenance and unescaped label even
                        // when the selector wins. None of these hidden rows survives this step.
                        bind_scratch += heap_bytes
                            + 2 * (key.term().as_str().len() + key.campus().as_str().len()) as u64
                            + code.as_str().len() as u64
                            + header.provenance.payload_digest.as_str().len() as u64;
                        continue;
                    }
                    let row = bcsp_contracts::CatalogSubjectV1 {
                        target: key.clone(),
                        code: code.clone(),
                        label: bcsp_contracts::CatalogFieldKnowledge::absent(),
                        provenance: CatalogSubjectProvenanceV1::Catalog {
                            content_version: plan.version,
                            catalog: header.provenance.clone(),
                        },
                    };
                    incoming += serialized_bytes(&row)? - serialized_bytes(&row.label)?
                        + label_bytes
                        + u64::from(subject_count != 0);
                    subject_count += 1;
                }
                if let Some(content) = &plan.existing {
                    let credit = reservation.shared(content, plan.bytes);
                    shared.0 += credit.0;
                    shared.1 += credit.1;
                }
                bytes += plan.bytes + cache_entry_bytes(&key, &plan.publication) + 4 * incoming;
                reservation.check(bytes, shared, || discard.clone())?;
                let bind_peak = bytes
                    .saturating_sub(deferred + selector_labels)
                    .saturating_add(source_label_bytes)
                    .saturating_add(bind_scratch);
                reservation.check_working(bind_peak, shared, || discard.clone())?;
                prepared.push((key, plan, bind_peak, shared));
            }
            let mut subjects: BTreeMap<_, _> = std::mem::take(&mut discovery.subjects)
                .into_iter()
                .map(|s| ((s.target.clone(), s.code.clone()), s))
                .collect();
            let mut empty_cache = WindowCache::default();
            let cache = checkpoint
                .as_deref_mut()
                .map(|c| &mut c.cache)
                .unwrap_or(&mut empty_cache);
            cache.retain(|k, _| prepared.iter().any(|(key, _, _, _)| key == k));
            discovery.core_code_dictionaries = Vec::with_capacity(prepared.len());
            for (key, plan, bind_peak, credit) in prepared {
                check_prepared_rebuild_cancellation(cancellation)?;
                reservation.check_working(bind_peak, credit, || discard.clone())?;
                if let Some((content, summary)) = local_target_result(
                    plan.bind(read, &key, source.targets[&key].derivation_version),
                    &key,
                    isolate,
                    &mut unavailable_targets,
                )? {
                    cache.insert(key, content);
                    for s in summary.subjects {
                        subjects
                            .entry((s.target.clone(), s.code.clone()))
                            .or_insert(s);
                    }
                    discovery
                        .core_code_dictionaries
                        .push(summary.core_dictionary);
                }
            }
            discovery.subjects = subjects
                .into_values()
                .filter(|s| cache.contains_key(&s.target))
                .collect();
            discovery.subjects.shrink_to_fit();
            reservation.check(bytes, shared, || discard.clone())?;
            labels.restore(&mut discovery);
            #[cfg(test)]
            SIZE_DISCOVERY.with(|s| {
                if let Some((slots, _, check)) = s.take() {
                    check();
                    discovery.targets.reserve_exact(slots);
                }
            });
            discovery
                .core_code_dictionaries
                .sort_by(|a, b| a.target.cmp(&b.target));
            Ok::<_, PreparedServingError>(Self {
                current_term: calendar.current_term().clone(),
                payload: Arc::new(PreparedWindowDiscovery {
                    discovery,
                    discovered_targets,
                    cache: cache.clone(),
                    bytes: 0,
                    source,
                }),
                unavailable_targets,
                capacity_targets: BTreeSet::new(),
                rebuilding_discovery: false,
                open: BTreeMap::new(),
                fts_failed_targets: BTreeSet::new(),
                fts_failed: false,
                incomplete_ranking: previous.is_some_and(|old| old.incomplete_ranking),
                heavy_failures: BTreeMap::new(),
                bytes: 0,
            })
        })?;
        for (key, generation) in &window.payload.source.targets {
            if reused.contains(key) {
                if let Some(open) = previous.and_then(|old| old.open.get(key)) {
                    window.open.insert(key.clone(), open.clone());
                }
                continue;
            }
            let result = (|| {
                loop {
                    check_prepared_rebuild_cancellation(cancellation)?;
                    let state = storage.with_catalog_read(|read| read.state(key))?;
                    if Self::generation(&state) != *generation {
                        return Err(PreparedServingError::PublicationChanged);
                    }
                    #[cfg(test)]
                    BEFORE_OPEN_READ.with(|hook| {
                        let callback = {
                            let mut slot = hook.borrow_mut();
                            if slot.as_ref().is_some_and(|(k, _)| k == key) {
                                slot.take()
                            } else {
                                None
                            }
                        };
                        if let Some((_, run)) = callback {
                            run();
                        }
                    });
                    let open = WindowOpenState::read(storage, key)?;
                    if state.complete.open_catalog_content_version == open.version
                        && state.complete.open_lkg_attempt_id == open.lkg
                    {
                        return Ok(open);
                    }
                    if affected.is_none_or(|scope| scope.contains(key)) {
                        return Err(PreparedServingError::PublicationChanged);
                    }
                    // The Catalog generation is checked again on every retry of this one target.
                }
            })();
            if let Some(open) =
                local_target_result(result, key, isolate, &mut window.unavailable_targets)?
            {
                window.open.insert(key.clone(), open);
            }
        }
        if storage.discovery_state()? != window.source.discovery {
            return Err(PreparedServingError::PublicationChanged);
        }
        if let Some(old) = previous {
            window.retain_heavy_failures(old, verify_heavy);
        }
        if let Some(cp) = checkpoint.as_deref_mut() {
            cp.heavy_failures.retain(|k, f| {
                f.probe_pending |= window.failure_source_changed(k, f);
                window.covers(k)
            });
            cp.fts_failed_targets.retain(|k| window.covers(k));
            window.heavy_failures = std::mem::take(&mut cp.heavy_failures);
            window.capacity_targets = std::mem::take(&mut cp.capacity_targets);
            window.fts_failed_targets = std::mem::take(&mut cp.fts_failed_targets);
            window.fts_failed = cp.fts_failed;
            window.incomplete_ranking = cp.incomplete_ranking;
        }
        let mut result_window = window;
        let mut transfer = RecoveryTransfer {
            checkpoint,
            window: &mut result_window,
        };
        let window = &mut *transfer.window;
        window.finish()?;
        if !previous.is_some_and(|old| {
            Arc::ptr_eq(&old.payload, &window.payload)
                && window.open == old.open
                && window.heavy_failures == old.heavy_failures
                && window.unavailable_targets == old.unavailable_targets
                && window.incomplete_ranking == old.incomplete_ranking
                && window.fts_failed == old.fts_failed
                && window.fts_failed_targets == old.fts_failed_targets
                && window.capacity_targets == old.capacity_targets
        }) {
            reservation.check(window.bytes, reservation.window_credit(window), || {
                previous
                    .into_iter()
                    .flat_map(|old| old.cache.iter())
                    .filter(|(k, c)| {
                        window
                            .cache
                            .get(*k)
                            .is_none_or(|next| !Arc::ptr_eq(&next.content, &c.content))
                    })
                    .map(|(k, _)| k.clone())
                    .collect()
            })?;
        }
        transfer.checkpoint = None;
        drop(transfer);
        Ok(result_window)
    }

    // Every fallible size calculation precedes this transfer. Until both Arc
    // allocations are exclusively owned, the original directory remains recoverable.
    pub(super) fn mask_exclusive(
        current: Arc<Self>,
        plan: WindowMask,
    ) -> Result<Arc<Self>, Arc<Self>> {
        let mut old = Arc::try_unwrap(current)?;
        let WindowMask {
            mut window,
            changes_payload,
            payload_bytes,
        } = plan;
        if changes_payload {
            drop(window.payload);
            let mut payload = match Arc::try_unwrap(old.payload) {
                Ok(payload) => payload,
                Err(shared) => {
                    old.payload = shared;
                    return Err(Arc::new(old));
                }
            };
            payload.prune(|k| {
                window.unavailable_targets.contains(k) && !window.capacity_targets.contains(k)
            });
            payload.bytes = payload_bytes;
            window.payload = Arc::new(payload);
        }
        Ok(Arc::new(window))
    }

    pub(super) fn retire_discovery(
        current: Arc<Self>,
        changed: &BTreeSet<TermCampusKey>,
    ) -> (Arc<Self>, Result<(), PreparedServingError>) {
        let mut window = match Arc::try_unwrap(current) {
            Ok(window) => window,
            Err(pinned) => return (pinned, Err(PreparedServingError::LiveGenerationOverlap)),
        };
        let mut payload = match Arc::try_unwrap(window.payload) {
            Ok(payload) => payload,
            Err(pinned) => {
                window.payload = pinned;
                return (
                    Arc::new(window),
                    Err(PreparedServingError::LiveGenerationOverlap),
                );
            }
        };
        payload.discovery.sources = Vec::new();
        payload.discovery.targets = Vec::new();
        payload.discovery.subjects = Vec::new();
        payload.discovery.core_code_dictionaries = Vec::new();
        payload.cache.retain(|k, _| !changed.contains(k));
        window.rebuilding_discovery = true;
        window.payload = Arc::new(payload);
        let sized = window.finish();
        (Arc::new(window), sized)
    }

    pub(super) fn share(self, old: Option<&Arc<Self>>) -> Arc<Self> {
        if let Some(old) = old
            && !old.rebuilding_discovery
            && self.current_term == old.current_term
            && self.source == old.source
            && self.open == old.open
            && self.discovered_targets == old.discovered_targets
            && self.unavailable_targets == old.unavailable_targets
            && self.capacity_targets == old.capacity_targets
            && self.heavy_failures == old.heavy_failures
            && self.incomplete_ranking == old.incomplete_ranking
            && self.fts_failed == old.fts_failed
            && self.fts_failed_targets == old.fts_failed_targets
            && self.discovery.status == old.discovery.status
            && self.discovery.targets == old.discovery.targets
            && self.discovery.sources == old.discovery.sources
            && self.discovery.subjects == old.discovery.subjects
            && self.discovery.core_code_dictionaries == old.discovery.core_code_dictionaries
            && self.cache.len() == old.cache.len()
            && self.cache.iter().all(|(k, c)| {
                old.cache
                    .get(k)
                    .is_some_and(|p| Arc::ptr_eq(&p.content, &c.content))
            })
        {
            old.clone()
        } else {
            Arc::new(self)
        }
    }

    pub(super) fn source_changed(
        &self,
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
    ) -> Result<bool, PreparedServingError> {
        let calendar = RutgersTermWindow::at(now, RutgersTermWindowScope::Local)?;
        if calendar.current_term() != &self.current_term
            || storage.discovery_state()? != self.source.discovery
        {
            return Ok(true);
        }
        let changed = storage.with_catalog_read(|read| {
            for k in calendar
                .visible_terms()
                .iter()
                .flat_map(|t| product_target_keys(t.term()))
            {
                match read.state(&k).map_err(PreparedServingError::from) {
                    Ok(state) if self.source.targets.get(&k) != Some(&Self::generation(&state)) => {
                        return Ok(true);
                    }
                    Err(e)
                        if e.is_source_integrity_failure()
                            && !self.unavailable_targets.contains(&k) =>
                    {
                        return Ok(true);
                    }
                    Err(e) if !e.is_source_integrity_failure() => return Err(e),
                    _ => {}
                }
            }
            let mut published = read.discovery()?;
            let labels = SelectorLabels::take(&mut published);
            let mut selector = to_catalog_discovery_response_v1(&published, &[], now)?;
            selector
                .targets
                .retain(|r| self.covers(&r.key) && !self.unavailable_targets.contains(&r.key));
            selector
                .subjects
                .retain(|s| self.cache.contains_key(&s.target));
            Ok::<_, PreparedServingError>(!labels.matches(&selector, &self.discovery))
        })?;
        if changed {
            return Ok(true);
        }
        for key in self.source.targets.keys() {
            match WindowOpenState::read(storage, key) {
                Ok(open) if self.open.get(key) != Some(&open) => return Ok(true),
                Err(e)
                    if e.is_source_integrity_failure()
                        && !self.unavailable_targets.contains(key) =>
                {
                    return Ok(true);
                }
                Err(e) if !e.is_source_integrity_failure() => return Err(e),
                _ => {}
            }
        }
        Ok(false)
    }

    pub(super) fn covers(&self, key: &TermCampusKey) -> bool {
        self.source.targets.contains_key(key)
            || (self.unavailable_targets.contains(key)
                && is_product_campus(key.campus().as_str())
                && RutgersTermWindow::at(self.discovery.observed_at, self.source.scope).is_ok_and(
                    |calendar| {
                        calendar
                            .visible_terms()
                            .iter()
                            .any(|entry| entry.term() == key.term())
                    },
                ))
    }

    pub(super) fn failure_source_changed(
        &self,
        key: &TermCampusKey,
        failure: &HeavyFailureSourceStamp,
    ) -> bool {
        let Some(catalog) = self.source.targets.get(key) else {
            return false;
        };
        if let Some(failed) = &failure.catalog {
            return !failed.same_catalog_source(catalog);
        }
        failure.open.as_ref().is_some_and(|(failed, open)| {
            !failed.same_catalog_source(catalog) || self.open.get(key) != Some(open)
        })
    }

    pub(super) fn verified_heavy_failure(&self, key: &TermCampusKey) -> bool {
        self.source.targets.contains_key(key)
            && self.heavy_failures.get(key).is_some_and(|failure| {
                (failure.catalog.is_some() || failure.open.is_some())
                    && !failure.probe_pending
                    && !self.failure_source_changed(key, failure)
            })
    }

    pub(super) fn retain_heavy_failures(
        &mut self,
        old: &Self,
        verify: Option<&BTreeSet<TermCampusKey>>,
    ) {
        for (key, stamp) in &old.heavy_failures {
            if self.covers(key) && !verify.is_some_and(|keys| keys.contains(key)) {
                if old.capacity_targets.contains(key)
                    && !self.unavailable_targets.contains(key)
                    && self.payload.source.targets.get(key) == old.source.targets.get(key)
                    && self.open.get(key) == old.open.get(key)
                {
                    self.capacity_targets.insert(key.clone());
                }
                self.unavailable_targets.insert(key.clone());
                let mut retained = stamp.clone();
                retained.probe_pending |= self.failure_source_changed(key, stamp);
                self.heavy_failures.insert(key.clone(), retained);
            }
        }
    }

    pub(super) fn record_heavy_failure(&mut self, key: &TermCampusKey, component: HeavyComponent) {
        self.unavailable_targets.insert(key.clone());
        self.capacity_targets.remove(key);
        if let Some(generation) = self.payload.source.targets.get(key) {
            let entry = self.heavy_failures.entry(key.clone()).or_default();
            entry.probe_pending = false;
            match component {
                HeavyComponent::Catalog => entry.catalog = Some(generation.clone()),
                HeavyComponent::Open => {
                    entry.open = Some((
                        generation.clone(),
                        self.open.get(key).cloned().unwrap_or_default(),
                    ))
                }
            }
        }
    }

    pub(super) fn generation(state: &CatalogReadState) -> FoundationCatalogGeneration {
        FoundationCatalogGeneration::from_catalog(
            state.catalog.as_ref(),
            state.derivation_version,
            state.complete.ready,
        )
    }

    fn normalize_capacity(&mut self) {
        self.capacity_targets.retain(|k| {
            !self.fts_failed
                && !self.fts_failed_targets.contains(k)
                && self.payload.source.targets.get(k).is_some_and(|g| g.ready)
                && self.heavy_failures.get(k).is_some_and(|f| f.probe_pending)
        });
    }
    pub(super) fn masked(&self, k: &TermCampusKey) -> bool {
        self.unavailable_targets.contains(k) && !self.capacity_targets.contains(k)
    }
    fn changes_payload(&self) -> bool {
        self.discovery.targets.iter().any(|t| self.masked(&t.key))
            || self.cache.keys().any(|k| self.masked(k))
    }
    pub(super) fn has_ranking_mask(&self, mask: &RankingMask) -> bool {
        self.fts_failed == mask.global
            && self.incomplete_ranking == mask.incomplete
            && self.fts_failed_targets == mask.partitions
            && mask.catalogs.iter().all(|k| self.masked(k))
    }
    pub(super) fn ranking_mask(
        &self,
        mask: &RankingMask,
    ) -> Result<Option<WindowMask>, PreparedServingError> {
        if self.has_ranking_mask(mask) {
            return Ok(None);
        }
        let mut w = self.clone();
        w.fts_failed = mask.global;
        w.incomplete_ranking = mask.incomplete;
        w.fts_failed_targets.clone_from(&mask.partitions);
        w.unavailable_targets
            .extend(mask.partitions.iter().chain(&mask.catalogs).cloned());
        w.capacity_targets.retain(|k| !mask.catalogs.contains(k));
        w.normalize_capacity();
        let changes = w.changes_payload();
        let payload = if changes {
            fn removed<T: serde::Serialize>(
                values: &[T],
                mask: impl Fn(&T) -> bool,
            ) -> Result<u64, PreparedServingError> {
                let mut count = 0;
                let mut bytes = 0;
                for v in values.iter().filter(|v| mask(v)) {
                    count += 1;
                    bytes += serialized_bytes(v)?;
                }
                Ok(bytes
                    + (values.len().saturating_sub(1) - (values.len() - count).saturating_sub(1))
                        as u64)
            }
            let cut = removed(&w.discovery.targets, |v| w.masked(&v.key))?
                + removed(&w.discovery.subjects, |v| w.masked(&v.target))?
                + removed(&w.discovery.core_code_dictionaries, |v| w.masked(&v.target))?;
            let entries = w
                .cache
                .iter()
                .filter(|(k, _)| w.masked(k))
                .map(|(k, c)| c.bytes + cache_entry_bytes(k, &c.publication))
                .sum::<u64>();
            w.payload
                .bytes
                .saturating_sub(4 * cut + discovery_spare_bytes(&w.discovery) + entries)
        } else {
            w.payload.bytes
        };
        w.bytes = w.index_bytes(payload);
        Ok(Some(WindowMask {
            window: w,
            changes_payload: changes,
            payload_bytes: payload,
        }))
    }
    pub(super) fn finish(&mut self) -> Result<(), PreparedServingError> {
        self.normalize_capacity();
        let masked = |k: &TermCampusKey| {
            self.unavailable_targets.contains(k) && !self.capacity_targets.contains(k)
        };
        if self
            .payload
            .discovery
            .targets
            .iter()
            .any(|t| masked(&t.key))
            || self.payload.cache.keys().any(masked)
        {
            if Arc::strong_count(&self.payload) == 1 {
                let p = Arc::make_mut(&mut self.payload);
                p.prune(masked);
                p.bytes = 0;
            } else {
                // Copy only surviving rows. In particular a failed campus's large labels
                // are never cloned just to discard them.
                let old = &self.payload;
                fn kept<T: Clone>(items: &[T], keep: impl Fn(&T) -> bool) -> Vec<T> {
                    let mut result = Vec::with_capacity(items.iter().filter(|v| keep(v)).count());
                    result.extend(items.iter().filter(|v| keep(v)).cloned());
                    result
                }
                self.payload = Arc::new(PreparedWindowDiscovery {
                    discovery: CatalogDiscoveryResponseV1 {
                        contract_version: old.discovery.contract_version,
                        observed_at: old.discovery.observed_at,
                        status: old.discovery.status.clone(),
                        sources: old.discovery.sources.clone(),
                        targets: kept(&old.discovery.targets, |v| !masked(&v.key)),
                        subjects: kept(&old.discovery.subjects, |v| !masked(&v.target)),
                        core_code_dictionaries: kept(&old.discovery.core_code_dictionaries, |v| {
                            !masked(&v.target)
                        }),
                    },
                    discovered_targets: old.discovered_targets.clone(),
                    source: old.source.clone(),
                    cache: WindowCache(Arc::new(
                        old.cache
                            .iter()
                            .filter(|(k, _)| !masked(k))
                            .map(|(k, c)| (k.clone(), c.clone()))
                            .collect(),
                    )),
                    bytes: 0,
                });
            }
        }
        if let Some(p) = Arc::get_mut(&mut self.payload) {
            p.bytes = directory_metadata_bytes(&p.discovery, &p.source)?
                + size_of::<PreparedWindowDiscovery>() as u64
                + arc_header_bytes()
                + p.discovered_targets.iter().map(key_bytes).sum::<u64>();
            p.bytes += arc_header_bytes() + size_of::<CacheMap>() as u64;
            for (key, cached) in p.cache.iter() {
                p.bytes += cached.bytes + cache_entry_bytes(key, &cached.publication);
            }
        }
        self.bytes = self.index_bytes(self.payload.bytes);
        Ok(())
    }
    fn index_bytes(&self, payload: u64) -> u64 {
        let mut bytes = payload
            + size_of::<Self>() as u64
            + arc_header_bytes()
            + self.current_term.as_str().len() as u64;
        for key in self
            .unavailable_targets
            .iter()
            .chain(&self.fts_failed_targets)
            .chain(&self.capacity_targets)
        {
            bytes = bytes.saturating_add(key_bytes(key));
        }
        for key in self.open.keys() {
            bytes = bytes.saturating_add(key_bytes(key) + size_of::<WindowOpenState>() as u64);
        }
        for (key, stamp) in &self.heavy_failures {
            bytes = bytes.saturating_add(key_bytes(key) + size_of_val(stamp) as u64);
            for generation in stamp
                .catalog
                .iter()
                .chain(stamp.open.iter().map(|(g, _)| g))
            {
                bytes = bytes.saturating_add(
                    generation
                        .accepted_semantic_sha256
                        .as_ref()
                        .map_or(0, |v| v.capacity() as u64),
                );
            }
        }
        bytes
    }

    pub(super) fn version(&self, target: &TermCampusKey) -> Option<CatalogContentVersion> {
        self.source
            .targets
            .get(target)?
            .catalog_content_version
            .try_into()
            .ok()
    }

    pub(super) fn is_ready(&self, target: &TermCampusKey) -> bool {
        self.source.targets.get(target).is_some_and(|g| g.ready)
            && !self.unavailable_targets.contains(target)
    }
}

#[cfg(test)]
type OpenReadHook = (TermCampusKey, Box<dyn FnOnce()>);
#[cfg(test)]
thread_local! {pub(super) static BOUND_TARGETS:std::cell::RefCell<Vec<TermCampusKey>>=const{std::cell::RefCell::new(Vec::new())};}
#[cfg(test)]
thread_local! {pub(super) static BEFORE_SUMMARY:std::cell::Cell<Option<OpenReadHook>>=const{std::cell::Cell::new(None)};}
#[cfg(test)]
type DiscoverySizeHook = (usize, usize, Box<dyn FnOnce()>);
#[cfg(test)]
thread_local! {static SIZE_DISCOVERY:std::cell::RefCell<Option<DiscoverySizeHook>>=const{std::cell::RefCell::new(None)};}
#[cfg(test)]
pub(super) fn size_next_selector(bytes: usize, before: impl FnOnce() + 'static) {
    SIZE_DISCOVERY.with(|s| {
        s.replace(Some((
            bytes.div_ceil(size_of::<bcsp_contracts::CatalogTargetV1>()),
            0,
            Box::new(before),
        )))
    });
}
#[cfg(test)]
pub(super) fn size_directory_source(bytes: usize) {
    SIZE_DISCOVERY.with(|slot| slot.replace(Some((0, bytes, Box::new(|| {})))));
}
#[cfg(test)]
pub(super) fn exact_selector_growth(bytes: u64, before: impl FnOnce() + 'static) {
    let n = size_of::<bcsp_contracts::CatalogTargetV1>();
    SIZE_DISCOVERY.with(|slot| {
        slot.replace(Some((
            bytes as usize / n,
            bytes as usize % n,
            Box::new(before),
        )))
    });
}
#[cfg(test)]
thread_local! {pub(super) static BEFORE_OPEN_READ:std::cell::RefCell<Option<OpenReadHook>>=const{std::cell::RefCell::new(None)};}

#[cfg(test)]
thread_local! { static VERIFIED_TARGETS:std::cell::RefCell<Vec<TermCampusKey>>=const {std::cell::RefCell::new(Vec::new())}; }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared_serving::term_residency::fixture::*;
    use bcsp_contracts::{CatalogFieldKnowledge, CatalogSubjectProvenanceV1};

    fn selector_without_subjects(db: &mut OperationalStorage, term: &TermId) {
        let body = serde_json::to_vec(&serde_json::json!({
            "sourceVersion":"fixture-v2",
            "terms":[{"termId":term,"year":2026,"termCode":"9","display":"Fall","published":true}],
            "campuses":[{"campusCode":"NB","display":"New Brunswick","enabled":true}],
            "targets":[{"termId":term,"campusCode":"NB","enabled":true}],"subjects":[]
        }))
        .unwrap();
        let source = bcsp_rutgers_client::DiscoverySourceInput::selector(
            bcsp_rutgers_client::decode_discovery_payload(&body).unwrap(),
            bcsp_rutgers_client::SourceProvenance::from_body(
                "SELECTOR_FIXTURE",
                FIXTURE_NOW_RFC3339,
                &body,
            ),
        );
        let payload =
            bcsp_rutgers_client::DiscoverySnapshot::try_from_bundle(vec![source]).unwrap();
        let cmd = bcsp_catalog::to_discovery_refresh_command(
            &payload,
            super::super::tests::trace(222),
            FIXTURE_NOW_RFC3339,
            FIXTURE_NOW_RFC3339,
        )
        .unwrap();
        db.apply_discovery_refresh(cmd).unwrap();
    }

    #[test]
    fn cached_catalog_content_rebinds_provenance_and_restores_labels_after_selector_changes() {
        let now = fixture_now();
        let term = TermId::try_from("92026").unwrap();
        let terms = std::slice::from_ref(&term);
        let key = TermCampusKey::try_new("92026", "NB").unwrap();
        let omitted = TermCampusKey::try_new("92026", "NK").unwrap();
        let mut db = OperationalStorage::open_in_memory().unwrap();
        seed_full_window(&mut db, terms, 0);
        let first = PreparedWindowIndex::read(&mut db, now, None, false, None).unwrap();
        let label = |w: &PreparedWindowIndex| {
            w.discovery
                .subjects
                .iter()
                .find(|s| s.target == key && s.code.as_str() == SHARED_SUBJECT)
                .unwrap()
                .clone()
        };
        assert_eq!(
            label(&first).label,
            CatalogFieldKnowledge::present(SELECTOR_SUBJECT_LABEL.to_owned())
        );
        let cached = &first.cache[&key];
        publish_target_catalog(&mut db, &key, 0);
        selector_without_subjects(&mut db, &term);
        let next = PreparedWindowIndex::read(&mut db, now, Some(&first), false, None).unwrap();
        assert!(Arc::ptr_eq(&cached.content, &next.cache[&key].content));
        assert_ne!(
            first.source.targets[&key].last_published,
            next.source.targets[&key].last_published
        );
        let restored = label(&next);
        assert_eq!(
            restored.label,
            CatalogFieldKnowledge::present("Computer Science".to_owned())
        );
        assert!(
            matches!(restored.provenance,CatalogSubjectProvenanceV1::Catalog{catalog,..} if Some(catalog.observation_id)==next.source.targets[&key].last_published)
        );
        assert!(next.is_ready(&omitted));
        assert!(!next.discovered_targets.contains(&omitted));
        assert!(!next.cache.contains_key(&omitted));
        assert_eq!(next.discovery.core_code_dictionaries.len(), 1);
        assert!(next.bytes > next.cache[&key].bytes);
    }

    #[test]
    fn directory_verifies_key_metadata_without_section_payloads_and_isolates_damaged_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calendar.db");
        let mut db = OperationalStorage::open(&path).unwrap();
        let now = fixture_now();
        let term = TermId::try_from("92026").unwrap();
        let keys = seed_full_window(&mut db, std::slice::from_ref(&term), 0);
        let connection = Connection::open(&path).unwrap();
        let key = &keys[0];
        connection
            .execute(
                "UPDATE catalog_sections SET canonical_facts_json='{}' WHERE target_id=?1",
                [target_id(key)],
            )
            .unwrap();
        let first = PreparedWindowIndex::read(&mut db, now, None, false, None).unwrap();
        assert!(first.is_ready(key));
        connection
            .execute(
                "UPDATE catalog_sections SET canonical_sha256=?1 WHERE target_id=?2",
                params!["0".repeat(64), target_id(key)],
            )
            .unwrap();
        assert!(PreparedWindowIndex::read(&mut db, now, Some(&first), false, None).is_err());
        let next = PreparedWindowIndex::read(&mut db, now, Some(&first), true, None).unwrap();
        assert!(next.unavailable_targets.contains(key));
        assert!(!next.is_ready(key));
        assert!(!next.discovery.targets.iter().any(|t| &t.key == key));
        for healthy in &keys[1..] {
            assert!(next.is_ready(healthy));
            assert!(Arc::ptr_eq(
                &first.cache[healthy].content,
                &next.cache[healthy].content
            ));
        }
    }

    #[test]
    fn scoped_catalog_verification_walks_only_changed_uncached_or_recovering_targets() {
        let now = fixture_now();
        let terms = nine_target_terms();
        let mut db = OperationalStorage::open_in_memory().unwrap();
        let keys = seed_full_window(&mut db, &terms, 0);
        let mut previous = PreparedWindowIndex::read(&mut db, now, None, false, None).unwrap();
        publish_target_catalog(&mut db, &keys[1], 0);
        previous.unavailable_targets.insert(keys[2].clone());
        Arc::make_mut(&mut previous.payload).cache.remove(&keys[3]);
        VERIFIED_TARGETS.with(|walks| walks.borrow_mut().clear());
        let affected = BTreeSet::from([keys[0].clone()]);
        let next = PreparedWindowIndex::read_scoped(
            &mut db,
            now,
            Some(&previous),
            false,
            None,
            Some(&affected),
            None,
        )
        .unwrap();
        let walked =
            VERIFIED_TARGETS.with(|walks| walks.borrow().iter().cloned().collect::<BTreeSet<_>>());
        assert_eq!(
            walked,
            [keys[0].clone(), keys[2].clone(), keys[3].clone()]
                .into_iter()
                .collect()
        );
        assert_eq!(
            next.source.targets[&keys[1]],
            previous.source.targets[&keys[1]]
        );
        for key in &keys[4..] {
            assert!(Arc::ptr_eq(
                &previous.cache[key].content,
                &next.cache[key].content
            ));
        }
    }

    #[test]
    fn ready_selectable_target_with_no_core_options_has_a_dictionary() {
        let mut db = OperationalStorage::open_in_memory().unwrap();
        let now = fixture_now();
        let key = TermCampusKey::try_new("92026", "NB").unwrap();
        publish_selector_discovery(
            &mut db,
            std::slice::from_ref(key.term()),
            std::slice::from_ref(&key),
        );
        super::super::tests::publish_worker_catalog(&mut db, &key, 81, "No core codes");
        super::super::tests::publish_worker_open(&mut db, &key, 82, true);
        let window = PreparedWindowIndex::read(&mut db, now, None, false, None).unwrap();
        let dict = &window.discovery.core_code_dictionaries;
        assert_eq!(dict.len(), 1);
        assert_eq!(dict[0].target, key);
        assert!(dict[0].options.is_empty());
    }
}
