use super::*;
use std::sync::MutexGuard;
use window_summary::{HeavyComponent, WindowOpenState};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PreparedResidencyMetrics {
    pub term_builds_started: u64,
    pub term_builds_published: u64,
    pub resident_estimated_bytes: u64,
    pub peak_estimated_bytes: u64,
    pub budget_rejections: u64,
}

#[derive(Default, PartialEq, Eq)]
pub(super) enum PreparedResidencyPolicy {
    #[default]
    EagerWindow,
    RequestedTerm,
}

#[derive(Clone)]
struct LocalRanking {
    revision: u64,
    needs_verification: bool,
    evidence: Arc<RankingEvidence>,
}
impl Default for LocalRanking {
    fn default() -> Self {
        static DORMANT: std::sync::LazyLock<Arc<RankingEvidence>> =
            std::sync::LazyLock::new(Arc::default);
        Self {
            revision: 0,
            needs_verification: false,
            evidence: DORMANT.clone(),
        }
    }
}
impl Deref for LocalRanking {
    type Target = RankingEvidence;
    fn deref(&self) -> &Self::Target {
        &self.evidence
    }
}

#[derive(Default)]
struct RankingEvidence {
    targets: BTreeMap<TermCampusKey, FoundationCatalogGeneration>,
    signatures: Option<CourseFtsSignatures>,
}

impl RankingEvidence {
    fn partition(
        &self,
        key: &TermCampusKey,
    ) -> Option<&bcsp_operational_storage::CourseFtsCorpusSignature> {
        self.signatures.as_ref().and_then(|s| s.by_target.get(key))
    }
    fn bytes(&self) -> u64 {
        Self::estimate(&self.targets, self.signatures.as_ref())
    }
    #[cfg(test)]
    fn upper_bound(targets: &BTreeMap<TermCampusKey, FoundationCatalogGeneration>) -> u64 {
        Self::estimate(targets, None)
            + 64
            + targets
                .keys()
                .map(|k| {
                    key_bytes(k)
                        + size_of::<bcsp_operational_storage::CourseFtsCorpusSignature>() as u64
                        + 64
                })
                .sum::<u64>()
    }
    fn estimate(
        targets: &BTreeMap<TermCampusKey, FoundationCatalogGeneration>,
        signatures: Option<&CourseFtsSignatures>,
    ) -> u64 {
        let mut bytes = size_of::<Self>() as u64 + arc_header_bytes();
        if let Some(signatures) = signatures {
            bytes = bytes.saturating_add(signatures.corpus.sha256.capacity() as u64);
            for (key, sig) in &signatures.by_target {
                bytes = bytes.saturating_add(
                    key_bytes(key) + size_of_val(sig) as u64 + sig.sha256.capacity() as u64,
                );
            }
        }
        for (key, generation) in targets {
            bytes = bytes.saturating_add(
                key_bytes(key)
                    + size_of_val(generation) as u64
                    + generation
                        .accepted_semantic_sha256
                        .as_ref()
                        .map_or(0, |s| s.capacity() as u64),
            );
        }
        bytes
    }
}

#[derive(Default)]
struct AllocationLifetime(Mutex<Vec<Weak<AtomicU64>>>);
impl AllocationLifetime {
    fn register(&self, counter: &Arc<AtomicU64>) {
        let mut observers = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let weak = Arc::downgrade(counter);
        if !observers.iter().any(|old| old.ptr_eq(&weak)) {
            observers.push(weak);
        }
    }
}
impl Clone for AllocationLifetime {
    fn clone(&self) -> Self {
        Self::default()
    }
}
impl Drop for AllocationLifetime {
    fn drop(&mut self) {
        for counter in self
            .0
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
        {
            counter.fetch_add(1, Ordering::Release);
        }
    }
}

#[derive(Clone)]
pub(super) struct PreparedLocalSnapshot {
    pub window: Arc<PreparedWindowIndex>,
    pub fts: Option<Arc<PreparedFtsIndex>>,
    ranking: LocalRanking,
    pub resident: Option<PreparedResidentTerm>,
    pub resident_estimated_bytes: u64,
    lifetime: AllocationLifetime,
}

#[derive(Clone)]
pub(super) struct PreparedResidentTerm {
    pub term: TermId,
    pub foundation: Arc<PreparedTermFoundation>,
    pub open: BTreeMap<TermCampusKey, PreparedOpenOverlay>,
    // Every generation in this residency epoch releases its data before the lease.
    pub lease: Arc<TermLease>,
}

pub(super) struct PreparedTermFoundation {
    pub catalogs: BTreeMap<TermCampusKey, PreparedTargetCatalog>,
    pub corpus: Option<Arc<PreparedCatalogCorpus>>,
    bytes: u64,
}

#[derive(Default)]
pub(super) struct LocalAllocations {
    releases: Arc<AtomicU64>,
    budget_rejections: AtomicU64,
    pub(super) peak_bytes: AtomicU64,
    pub(super) writer: Mutex<()>,
    live: Mutex<Vec<Weak<PreparedLocalSnapshot>>>,
    ranking_rejection: Mutex<Option<RankingCapacityRejection>>,
    lock: Mutex<()>,
    changed: Condvar,
}

impl LocalAllocations {
    pub(super) fn count_budget<T>(
        &self,
        result: Result<T, PreparedServingError>,
    ) -> Result<T, PreparedServingError> {
        if matches!(
            result,
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ) {
            self.budget_rejections.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub(super) fn try_writer(&self) -> Result<MutexGuard<'_, ()>, PreparedServingError> {
        match self.writer.try_lock() {
            Ok(guard) => Ok(guard),
            Err(std::sync::TryLockError::Poisoned(poison)) => Ok(poison.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                Err(PreparedServingError::SnapshotRebuilding)
            }
        }
    }

    fn retained(&self) -> LiveLocalBytes {
        let mut usage = LiveLocalBytes::default();
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|weak| {
                if let Some(s) = weak.upgrade() {
                    usage.add(&s);
                    true
                } else {
                    false
                }
            });
        usage
    }

    pub(super) fn older(
        &self,
        current: Option<&PreparedLocalSnapshot>,
    ) -> Vec<Weak<PreparedLocalSnapshot>> {
        let current = current.map(std::ptr::from_ref);
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|w| w.strong_count() > 0 && Some(w.as_ptr()) != current)
            .cloned()
            .collect()
    }

    pub(super) fn reserve(
        &self,
        candidate: &PreparedServingSnapshot,
        base: Option<&PreparedServingSnapshot>,
        published: &[Arc<PreparedServingSnapshot>],
        retry: bool,
    ) -> Result<u64, PreparedServingError> {
        let mut tracked = self.live.lock().unwrap_or_else(|p| p.into_inner());
        let mut usage = LiveLocalBytes::default();
        tracked.retain(|weak| {
            if let Some(s) = weak.upgrade() {
                usage.add(&s);
                true
            } else {
                false
            }
        });
        let snapshots = std::iter::once(candidate).chain(published.iter().map(Arc::as_ref));
        let eager = eager_resident_peak(snapshots.filter_map(|s| match &s.0 {
            SnapshotData::Local(local) => {
                usage.add(local);
                None
            }
            SnapshotData::Eager(eager) => Some(eager),
        }));
        let peak = usage.bytes.saturating_add(eager);
        // Both successful and rejected materialized generations contribute to the observed peak.
        self.peak_bytes.fetch_max(peak, Ordering::Relaxed);
        if peak > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET && retry {
            let pair = candidate.replacement_peak(base);
            if pair > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
                if base
                    .and_then(PreparedServingSnapshot::local)
                    .zip(candidate.local())
                    .is_some_and(|(old, new)| old.can_reduce_overlap(new))
                {
                    return Err(PreparedServingError::TermDrainRequired);
                }
                return Err(PreparedServingError::LiveGenerationOverlap);
            }
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        ensure_prepared_resident_budget(peak)?;
        if let SnapshotData::Local(s) = &candidate.0
            && !tracked.iter().any(|w| w.as_ptr() == Arc::as_ptr(s))
        {
            s.lifetime.register(&self.releases);
            tracked.push(Arc::downgrade(s));
        }
        Ok(peak)
    }

    pub(super) fn notify(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.changed.notify_all();
    }

    fn wait(
        &self,
        lease: &Weak<TermLease>,
        timeout: Duration,
        closed: &AtomicBool,
    ) -> Result<(), PreparedServingError> {
        let guard = self
            .lock
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        let (_guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |_| {
                lease.strong_count() != 0 && !closed.load(Ordering::Acquire)
            })
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        if lease.strong_count() != 0 || closed.load(Ordering::Acquire) {
            Err(PreparedServingError::SnapshotRebuilding)
        } else {
            Ok(())
        }
    }
}

pub(super) struct TermLease(Arc<LocalAllocations>);
impl Drop for TermLease {
    fn drop(&mut self) {
        self.0.notify();
    }
}

impl LocalAllocations {
    fn externally_pinned(
        &self,
        current: &Arc<PreparedServingSnapshot>,
        dirty: &PreparedDirtyState,
        outer_owners: usize,
    ) -> bool {
        let SnapshotData::Local(inner) = &current.0 else {
            return Arc::strong_count(current) > outer_owners;
        };
        let tracked = self.live.lock().unwrap_or_else(|p| p.into_inner());
        let outer_weak = dirty
            .live_snapshots
            .iter()
            .filter(|w| w.as_ptr() == Arc::as_ptr(current))
            .count();
        let inner_weak = tracked
            .iter()
            .filter(|w| w.as_ptr() == Arc::as_ptr(inner))
            .count();
        Arc::strong_count(current) != outer_owners
            || Arc::strong_count(inner) != 1
            || Arc::weak_count(current) > outer_weak
            || Arc::weak_count(inner) > inner_weak
    }

    pub(super) fn take_exclusive_local(
        &self,
        slot: &mut Option<Arc<PreparedServingSnapshot>>,
        dirty: &mut PreparedDirtyState,
    ) -> Result<PreparedLocalSnapshot, PreparedServingError> {
        let current = slot.as_mut().ok_or(PreparedServingError::SupersededBuild)?;
        let SnapshotData::Local(inner) = &current.0 else {
            return Err(PreparedServingError::SupersededBuild);
        };
        let mut tracked = self.live.lock().unwrap_or_else(|p| p.into_inner());
        dirty
            .live_snapshots
            .retain(|w| w.strong_count() > 0 && w.as_ptr() != Arc::as_ptr(current));
        tracked.retain(|w| w.strong_count() > 0 && w.as_ptr() != Arc::as_ptr(inner));
        // get_mut atomically requires a single strong owner and zero weak owners. This
        // excludes racing Weak::upgrade and frees both ArcInner blocks at unwrap.
        let exclusive = Arc::get_mut(current).is_some_and(|outer| match &mut outer.0 {
            SnapshotData::Local(inner) => Arc::get_mut(inner).is_some(),
            SnapshotData::Eager(_) => false,
        });
        if !exclusive {
            dirty.live_snapshots.push(Arc::downgrade(current));
            if let SnapshotData::Local(inner) = &current.0 {
                tracked.push(Arc::downgrade(inner));
            }
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        debug_assert_eq!(Arc::weak_count(current), 0);
        let outer = Arc::into_inner(slot.take().unwrap()).expect("exclusive Local wrapper");
        let SnapshotData::Local(inner) = outer.0 else {
            unreachable!()
        };
        debug_assert_eq!(Arc::weak_count(&inner), 0);
        Ok(Arc::into_inner(inner).expect("exclusive Local snapshot"))
    }
}

pub(super) enum InstallSnapshot {
    Prepared(PreparedServingSnapshot),
    Local(PreparedLocalSnapshot),
}

impl From<PreparedLocalSnapshot> for InstallSnapshot {
    fn from(s: PreparedLocalSnapshot) -> Self {
        Self::Local(s)
    }
}
impl From<PreparedServingSnapshot> for InstallSnapshot {
    fn from(s: PreparedServingSnapshot) -> Self {
        Self::Prepared(s)
    }
}
impl InstallSnapshot {
    pub(super) fn local(&self) -> Option<&PreparedLocalSnapshot> {
        match self {
            Self::Local(s) => Some(s),
            Self::Prepared(s) => s.local(),
        }
    }
    pub(super) fn wrap(self) -> PreparedServingSnapshot {
        match self {
            Self::Local(s) => PreparedServingSnapshot::local_snapshot(s),
            Self::Prepared(s) => s,
        }
    }
}

impl PreparedServingSnapshot {
    pub(super) fn eager_snapshot(eager: PreparedEagerSnapshot) -> Self {
        Self(SnapshotData::Eager(eager))
    }
    pub(super) fn local_snapshot(local: PreparedLocalSnapshot) -> Self {
        Self(SnapshotData::Local(Arc::new(local)))
    }
    pub(super) fn eager(&self) -> Option<&PreparedEagerSnapshot> {
        if let SnapshotData::Eager(eager) = &self.0 {
            Some(eager)
        } else {
            None
        }
    }
    #[cfg(test)]
    pub(super) fn eager_mut(&mut self) -> &mut PreparedEagerSnapshot {
        match &mut self.0 {
            SnapshotData::Eager(eager) => eager,
            SnapshotData::Local(_) => panic!("expected eager fixture"),
        }
    }
    pub(super) fn local(&self) -> Option<&PreparedLocalSnapshot> {
        if let SnapshotData::Local(local) = &self.0 {
            Some(local)
        } else {
            None
        }
    }
    pub(crate) fn requested_term_policy(&self) -> bool {
        self.local().is_some()
    }

    pub fn resident_term(&self) -> Option<&TermId> {
        match &self.0 {
            SnapshotData::Local(s) => s.resident.as_ref().map(|r| &r.term),
            SnapshotData::Eager(s) => {
                let mut terms = s.foundation.catalogs.keys().map(TermCampusKey::term);
                let first = terms.next()?;
                terms.all(|t| t == first).then_some(first)
            }
        }
    }
    pub fn is_resident(&self, target: &TermCampusKey) -> bool {
        self.entry(target).is_some()
    }
    pub(super) fn entry(&self, target: &TermCampusKey) -> Option<&PreparedTargetCatalog> {
        match &self.0 {
            SnapshotData::Local(s) => s.resident.as_ref()?.foundation.catalogs.get(target),
            SnapshotData::Eager(s) => s.foundation.catalogs.get(target),
        }
    }
    pub(super) fn overlay(&self, target: &TermCampusKey) -> Option<&PreparedOpenOverlay> {
        match &self.0 {
            SnapshotData::Local(s) => s.resident.as_ref()?.open.get(target),
            SnapshotData::Eager(s) => s.open.get(target),
        }
    }
    pub(super) fn source(&self) -> &FoundationSourceGeneration {
        match &self.0 {
            SnapshotData::Local(s) => &s.window.source,
            SnapshotData::Eager(s) => &s.foundation.source_generation,
        }
    }
    pub(super) fn unavailable_targets(&self) -> &BTreeSet<TermCampusKey> {
        match &self.0 {
            SnapshotData::Local(s) => &s.window.unavailable_targets,
            SnapshotData::Eager(s) => &s.foundation.unavailable_targets,
        }
    }
    pub(super) fn fts_failed_targets(&self) -> &BTreeSet<TermCampusKey> {
        match &self.0 {
            SnapshotData::Local(s) => &s.window.fts_failed_targets,
            SnapshotData::Eager(s) => &s.foundation.fts_failed_targets,
        }
    }
    pub(super) fn fts_healthy(&self) -> bool {
        match &self.0 {
            SnapshotData::Local(s) => !s.window.fts_failed,
            SnapshotData::Eager(s) => s.foundation.fts.healthy(),
        }
    }
    pub(super) fn fts_index(&self) -> Result<&PreparedFtsIndex, PreparedServingError> {
        match &self.0 {
            SnapshotData::Local(s) => s
                .fts
                .as_deref()
                .ok_or(PreparedServingError::PreparedFtsUnavailable),
            SnapshotData::Eager(s) => Ok(&s.foundation.fts),
        }
    }
    pub(super) fn resident_estimated_bytes(&self) -> u64 {
        match &self.0 {
            SnapshotData::Local(s) => s.resident_estimated_bytes,
            SnapshotData::Eager(s) => s.resident_estimated_bytes,
        }
    }
    pub(super) fn foundation_bytes(&self) -> u64 {
        match &self.0 {
            SnapshotData::Local(s) => s.resident.as_ref().map_or(0, |r| r.foundation.bytes),
            SnapshotData::Eager(s) => s.foundation.resident_estimated_bytes,
        }
    }
}

// The first SQLite cache has its own allowance. A second live cache, both sets of
// prefix checkpoints and each distinct proof of the ranking participate in the Local cap.
#[derive(Clone, Copy, Eq, PartialEq)]
struct RankingCapacityRejection {
    window_digest: [u8; 32],
    window_bytes: u64,
    corpus_digest: Option<[u8; 32]>,
    revision: u64,
    bytes: u64,
}

// Process-local keys suffice because capacity proofs never leave this registry's process.
pub(super) struct ProcessDigest([std::hash::DefaultHasher; 4]);
impl Default for ProcessDigest {
    fn default() -> Self {
        use std::hash::{BuildHasher, RandomState};
        static KEYS: std::sync::LazyLock<[RandomState; 4]> =
            std::sync::LazyLock::new(|| std::array::from_fn(|_| RandomState::new()));
        Self(std::array::from_fn(|i| KEYS[i].build_hasher()))
    }
}
impl ProcessDigest {
    pub(super) fn write_hash(&mut self, input: impl std::hash::Hash) {
        for h in &mut self.0 {
            input.hash(h);
        }
    }
    pub(super) fn checkpoint(&self) -> [u8; 32] {
        use std::hash::Hasher;
        let mut out = [0; 32];
        for (chunk, h) in out.chunks_exact_mut(8).zip(&self.0) {
            chunk.copy_from_slice(&h.finish().to_le_bytes());
        }
        out
    }
}
impl std::fmt::Write for ProcessDigest {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        use std::hash::Hasher;
        for h in &mut self.0 {
            h.write(s.as_bytes());
        }
        Ok(())
    }
}
fn source_digest(value: std::fmt::Arguments<'_>) -> [u8; 32] {
    let mut h = ProcessDigest::default();
    std::fmt::write(&mut h, value).expect("infallible digest writer");
    h.checkpoint()
}

fn window_digest(window: &PreparedWindowIndex) -> [u8; 32] {
    source_digest(format_args!(
        "{:?}/{}/{:?}/{}/{}/{:?}/{:?}/{:?}",
        window.current_term,
        window.bytes,
        window.source,
        window.fts_failed,
        window.incomplete_ranking,
        window.fts_failed_targets,
        window.unavailable_targets,
        window.capacity_targets
    ))
}

fn corpus_digest(sig: &bcsp_operational_storage::CourseFtsCorpusSignature) -> [u8; 32] {
    let hex = sig.sha256.as_bytes();
    let digit = |v: u8| if v <= b'9' { v - b'0' } else { v - b'a' + 10 };
    std::array::from_fn(|i| (digit(hex[2 * i]) << 4) | digit(hex[2 * i + 1]))
}

fn scan_digest(report: Option<&CourseFtsScan>) -> Option<[u8; 32]> {
    report.map(|r| {
        source_digest(format_args!(
            "{:?}/{}/{:?}",
            r.signatures.corpus, r.has_unassigned_rows, r.failed_targets
        ))
    })
}

impl LocalAllocations {
    fn matching_ranking_capacity(
        &self,
        window: &PreparedWindowIndex,
        revision: u64,
    ) -> Option<RankingCapacityRejection> {
        let saved = *self
            .ranking_rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        saved.filter(|r| r.revision == revision && r.window_digest == window_digest(window))
    }
    fn verify_ranking_capacity(
        &self,
        saved: RankingCapacityRejection,
        storage: &OperationalStorage,
        worker_free: bool,
    ) -> Result<(), PreparedServingError> {
        // Without receipts the operational corpus can change in a historical term. Its
        // streaming signature uses no per-owner map or all-target metadata vector.
        let matches = if worker_free {
            match saved.corpus_digest {
                Some(digest) => match storage.course_fts_corpus_signature() {
                    Ok(sig) => corpus_digest(&sig) == digest,
                    Err(e) => {
                        let error = PreparedServingError::from(e);
                        if !error.is_source_integrity_failure() {
                            return Err(error);
                        }
                        false
                    }
                },
                None => false,
            }
        } else {
            true
        };
        let mut slot = self
            .ranking_rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.as_ref() == Some(&saved) {
            if matches {
                return ensure_prepared_resident_budget(saved.bytes);
            }
            *slot = None;
        }
        Ok(())
    }
    fn directory_after_ranking(
        &self,
        result: Result<Option<FtsVerification>, PreparedServingError>,
        window: &PreparedWindowIndex,
        revision: u64,
        overflow: &mut Option<RankingCapacityRejection>,
    ) -> Result<Option<FtsVerification>, PreparedServingError> {
        if let Err(PreparedServingError::ResidentBudgetExceeded {
            estimated_bytes, ..
        }) = &result
            && let Some(proof) = self.matching_ranking_capacity(window, revision)
            && proof.bytes == *estimated_bytes
        {
            *overflow = Some(proof);
            return Ok(None);
        }
        result
    }

    fn retain_ranking_capacity(
        &self,
        mut proof: RankingCapacityRejection,
        window: &PreparedWindowIndex,
    ) -> Option<RankingCapacityRejection> {
        let mut slot = self
            .ranking_rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.as_ref() != Some(&proof) {
            return None;
        }
        proof.bytes = proof
            .bytes
            .saturating_sub(proof.window_bytes)
            .saturating_add(window.bytes);
        proof.window_bytes = window.bytes;
        proof.window_digest = window_digest(window);
        *slot = (proof.bytes > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET).then_some(proof);
        *slot
    }

    pub(super) fn rejected_ranking(&self, revision: u64, bytes: u64) -> bool {
        self.ranking_rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some_and(|saved| saved.revision == revision && saved.bytes == bytes)
    }
}

#[derive(Default)]
pub(super) struct RankingMask {
    pub global: bool,
    pub incomplete: bool,
    pub partitions: BTreeSet<TermCampusKey>,
    pub catalogs: BTreeSet<TermCampusKey>,
}

fn verify_ranking_catalogs(
    storage: &OperationalStorage,
    targets: &BTreeMap<TermCampusKey, FoundationCatalogGeneration>,
    isolate: bool,
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<BTreeSet<TermCampusKey>, PreparedServingError> {
    let mut failed = BTreeSet::new();
    for (key, expected) in targets {
        check_prepared_rebuild_cancellation(cancellation)?;
        let state = (|| {
            let catalog = storage.target_state(key)?;
            let derivation = catalog
                .as_ref()
                .map(|_| storage.catalog_derivation_version(key))
                .transpose()?;
            Ok(FoundationCatalogGeneration::from_catalog(
                catalog.as_ref(),
                derivation,
                expected.ready,
            ))
        })();
        if let Some(actual) = local_target_result(state, key, isolate, &mut failed)?
            && !expected.same_catalog_source(&actual)
        {
            return Err(PreparedServingError::PublicationChanged);
        }
    }
    Ok(failed)
}

fn verify_scan_stamp(
    storage: &OperationalStorage,
    expected: Option<[u8; 32]>,
    isolate: bool,
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<(), PreparedServingError> {
    let mut check = check_fts_scan(cancellation, "prepared_fts_verification_scan");
    let scan = match storage.visit_all_course_fts_documents(|_| check()) {
        Ok(corpus) => Some(CourseFtsScan {
            signatures: CourseFtsSignatures {
                corpus,
                by_target: BTreeMap::new(),
            },
            has_unassigned_rows: false,
            failed_targets: BTreeSet::new(),
        }),
        Err(_) if isolate => recover_fts(
            storage
                .verify_course_fts(
                    true,
                    check_fts_scan(cancellation, "prepared_fts_isolation_scan"),
                )
                .map_err(Into::into),
            true,
            cancellation,
        )?,
        Err(e) => return Err(e.into()),
    };
    if scan_digest(scan.as_ref()) != expected {
        return Err(PreparedServingError::PublicationChanged);
    }
    Ok(())
}

// Working space for reading FTS metadata is reserved before storage or the builder
// grows an owner table. The candidate's window can already be shared with the LKG.
#[derive(Default)]
pub(super) struct FtsWorkBudget {
    alone: u64,
    pair: u64,
    live: u64,
    drain: bool,
    retire_directory: bool,
}
impl FtsWorkBudget {
    fn new(
        local: &PreparedLocalSnapshot,
        old: Option<&PreparedLocalSnapshot>,
        allocations: &LocalAllocations,
    ) -> Self {
        let window = &local.window;
        let mut pair = LiveLocalBytes::default();
        let mut live = allocations.retained();
        if let Some(old) = old {
            pair.add(old);
            live.add(old);
        }
        let with_window = |set: &mut LiveLocalBytes| {
            let shared = set.observe_window(window);
            set.bytes
                .saturating_add(window.bytes.saturating_sub(shared))
        };
        Self {
            alone: window.bytes,
            pair: with_window(&mut pair),
            live: with_window(&mut live),
            drain: old.is_some_and(|s| {
                s.resident.is_some() || s.fts.is_some() || s.ranking.signatures.is_some()
            }),
            retire_directory: old.is_some_and(|s| !Arc::ptr_eq(window, &s.window)),
        }
    }
    pub(super) fn exceeds_alone(&self, bytes: u64) -> bool {
        self.alone.saturating_add(bytes) > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
    }
    pub(super) fn check(&self, bytes: u64) -> Result<(), PreparedServingError> {
        ensure_prepared_resident_budget(self.alone.saturating_add(bytes))?;
        if self.pair.saturating_add(bytes) > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
            return Err(if self.retire_directory {
                PreparedServingError::RankingDirectoryRequired
            } else if self.drain {
                PreparedServingError::TermDrainRequired
            } else {
                PreparedServingError::LiveGenerationOverlap
            });
        }
        if self.live.saturating_add(bytes) > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        Ok(())
    }
}

struct RankingProjection<'a> {
    rank_bytes: u64,
    shared_rank: Option<&'a Arc<RankingEvidence>>,
    index: Option<&'a Arc<PreparedFtsIndex>>,
    index_bytes: u64,
    healthy: bool,
}
impl<'a> RankingProjection<'a> {
    fn for_index(
        window: &PreparedWindowIndex,
        previous: Option<&'a PreparedLocalSnapshot>,
        signatures: Option<&CourseFtsSignatures>,
        index: Option<&'a Arc<PreparedFtsIndex>>,
        prefixes: u64,
        healthy: bool,
    ) -> Self {
        let reused = previous.filter(|s| {
            s.ranking.targets == window.source.targets
                && s.ranking.signatures.as_ref() == signatures
        });
        Self {
            rank_bytes: RankingEvidence::estimate(&window.source.targets, signatures),
            shared_rank: reused.map(|s| &s.ranking.evidence),
            index,
            index_bytes: prefixes + size_of::<PreparedFtsIndex>() as u64 + arc_header_bytes(),
            healthy,
        }
    }
    fn directory(dormant: &'a LocalRanking) -> Self {
        Self {
            rank_bytes: dormant.bytes(),
            shared_rank: Some(&dormant.evidence),
            index: None,
            index_bytes: 0,
            healthy: false,
        }
    }
    fn peak(
        &self,
        usage: &LiveLocalBytes,
        original: &Arc<PreparedWindowIndex>,
        plan: Option<&window_summary::WindowMask>,
    ) -> u64 {
        let window = plan.map_or(original.as_ref(), |p| &p.window);
        let masked = plan.is_some_and(|p| p.changes_payload);
        let credit = if plan.is_none() && usage.windows.contains(&Arc::as_ptr(original)) {
            window.bytes
        } else if !masked && usage.discoveries.contains(&Arc::as_ptr(&window.payload)) {
            window.payload.bytes
        } else {
            let nodes = if !masked && usage.cache_maps.contains(&window.cache.identity()) {
                window.cache.map_bytes()
            } else {
                0
            };
            nodes
                + window
                    .cache
                    .iter()
                    .filter(|(k, c)| {
                        (!masked || !window.masked(k))
                            && usage.contents.contains(&Arc::as_ptr(&c.content))
                    })
                    .map(|(_, c)| c.bytes)
                    .sum::<u64>()
        };
        let mut bytes = usage
            .bytes
            .saturating_add(PreparedLocalSnapshot::wrapper_bytes())
            .saturating_add(window.bytes.saturating_sub(credit));
        if !self
            .shared_rank
            .is_some_and(|r| usage.rankings.contains(&Arc::as_ptr(r)))
        {
            bytes = bytes.saturating_add(self.rank_bytes);
        }
        if !self
            .index
            .is_some_and(|i| usage.indexes.contains(&Arc::as_ptr(i)))
        {
            bytes = bytes.saturating_add(self.index_bytes);
            if self.healthy && usage.healthy_indexes > 0 {
                bytes = bytes.saturating_add(PREPARED_SQLITE_CACHE_BYTE_BUDGET);
            }
        }
        bytes
    }
}

struct FtsVerification {
    health: Option<(bool, BTreeSet<TermCampusKey>)>,
    catalogs: BTreeSet<TermCampusKey>,
}

impl FtsVerification {
    fn finish(
        self,
        storage: &OperationalStorage,
        local: &PreparedLocalSnapshot,
        isolate: bool,
        cancellation: Option<&PreparedRebuildCancellation>,
    ) -> Result<(), PreparedServingError> {
        let mut check = check_fts_scan(cancellation, "prepared_fts_verification_scan");
        let matches = if self
            .health
            .as_ref()
            .is_some_and(|(global, targets)| !global && targets.is_empty())
        {
            // The ordered corpus digest includes the owner and version of every row.
            // A new owner after the read mark was released requires no second owner map.
            let verified = recover_fts(
                storage
                    .visit_all_course_fts_documents(|_| check())
                    .map_err(Into::into),
                isolate,
                cancellation,
            )?;
            verified.as_ref() == local.ranking.signatures.as_ref().map(|s| &s.corpus)
        } else {
            let verified = recover_fts(
                storage
                    .verify_course_fts(isolate, check)
                    .map_err(Into::into),
                isolate,
                cancellation,
            )?;
            verified.as_ref().map(|r| &r.signatures) == local.ranking.signatures.as_ref()
                && verified.map(|r| (r.has_unassigned_rows, r.failed_targets)) == self.health
        };
        if !matches
            || verify_ranking_catalogs(storage, &local.ranking.targets, isolate, cancellation)?
                != self.catalogs
        {
            return Err(PreparedServingError::PublicationChanged);
        }
        Ok(())
    }
}

#[derive(Default, Clone)]
pub(super) struct ComponentVerification {
    catalogs: BTreeSet<TermCampusKey>,
    overlays: BTreeSet<TermCampusKey>,
    pub(super) ranking: bool,
    deferred_probes: BTreeSet<TermCampusKey>,
    probe_capacity: BTreeMap<TermId, ProbeCapacity>,
    new_probe_rejections: BTreeSet<TermId>,
}

impl PreparedLocalSnapshot {
    pub(super) fn directory_verified_capacity(&self, key: &TermCampusKey) -> bool {
        self.window.capacity_targets.contains(key)
            && self.fts.as_ref().is_none_or(|f| f.healthy())
            && !self.window.fts_failed
            && !self.window.fts_failed_targets.contains(key)
            && self.window.source.targets.get(key).is_some_and(|g| {
                g.ready
                    && self
                        .window
                        .open
                        .get(key)
                        .is_some_and(|o| o.version == g.catalog_content_version && o.lkg.is_some())
            })
    }

    pub(super) fn preserve_unverified(
        candidate: &Self,
        old: &Self,
        proof: Option<&ComponentVerification>,
    ) -> Result<Option<Self>, PreparedServingError> {
        let mut missing = Vec::new();
        for (key, stamp) in &old.window.heavy_failures {
            if !candidate.window.covers(key) {
                continue;
            }
            let next = candidate.window.heavy_failures.get(key);
            let mut carry = window_summary::HeavyFailureSourceStamp::default();
            if next.is_none_or(|s| s.catalog.is_none())
                && !proof.is_some_and(|p| p.catalogs.contains(key))
            {
                carry.catalog.clone_from(&stamp.catalog);
            }
            if next.is_none_or(|s| s.open.is_none())
                && !proof.is_some_and(|p| p.overlays.contains(key))
            {
                carry.open.clone_from(&stamp.open);
            }
            let deferred = proof.is_some_and(|p| p.deferred_probes.contains(key));
            if carry.catalog.is_some() || carry.open.is_some() || deferred {
                carry.probe_pending = deferred
                    || stamp.probe_pending
                    || candidate.window.failure_source_changed(key, stamp);
                missing.push((key.clone(), carry));
            }
        }
        let keep_ranking = !proof.is_some_and(|p| p.ranking)
            && ((old.window.incomplete_ranking && !candidate.window.incomplete_ranking)
                || (old.window.fts_failed && !candidate.window.fts_failed)
                || !old
                    .window
                    .fts_failed_targets
                    .is_subset(&candidate.window.fts_failed_targets));
        if missing.is_empty() && !keep_ranking {
            return Ok(None);
        }
        let mut local = candidate.clone();
        let window = Arc::make_mut(&mut local.window);
        for (key, carry) in missing {
            if local
                .resident
                .as_ref()
                .is_some_and(|r| r.foundation.catalogs.contains_key(&key))
            {
                return Err(PreparedServingError::SupersededBuild);
            }
            window.unavailable_targets.insert(key.clone());
            let next = window.heavy_failures.entry(key).or_default();
            next.probe_pending |= carry.probe_pending;
            if carry.catalog.is_some() {
                next.catalog = carry.catalog;
            }
            if carry.open.is_some() {
                next.open = carry.open;
            }
        }
        if keep_ranking {
            window.fts_failed |= old.window.fts_failed;
            window.incomplete_ranking |= old.window.incomplete_ranking;
            window
                .fts_failed_targets
                .extend(old.window.fts_failed_targets.iter().cloned());
            window
                .unavailable_targets
                .extend(window.fts_failed_targets.iter().cloned());
        }
        window.finish()?;
        local.resident_estimated_bytes = Self::estimate(
            &local.window,
            local.fts.as_deref(),
            &local.ranking,
            local.resident.as_ref(),
        );
        ensure_prepared_resident_budget(local.resident_estimated_bytes)?;
        Ok(Some(local))
    }

    pub(super) fn allocations(&self) -> Result<&LocalAllocations, PreparedServingError> {
        self.resident
            .as_ref()
            .map(|r| r.lease.0.as_ref())
            .ok_or(PreparedServingError::SnapshotUnavailable)
    }
    pub(super) fn directory(
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
        base: Option<&Self>,
        isolate: bool,
        cancellation: Option<&PreparedRebuildCancellation>,
    ) -> Result<Self, PreparedServingError> {
        let window = PreparedWindowIndex::read(
            storage,
            now,
            base.map(|s| s.window.as_ref()),
            isolate,
            cancellation,
        )?;
        Self::from_parts(Arc::new(window), None, LocalRanking::default(), None)
    }

    fn from_parts(
        window: Arc<PreparedWindowIndex>,
        fts: Option<Arc<PreparedFtsIndex>>,
        ranking: LocalRanking,
        resident: Option<PreparedResidentTerm>,
    ) -> Result<Self, PreparedServingError> {
        let resident_estimated_bytes =
            Self::estimate(&window, fts.as_deref(), &ranking, resident.as_ref());
        ensure_prepared_resident_budget(resident_estimated_bytes)?;
        Ok(Self {
            window,
            fts,
            ranking,
            resident,
            resident_estimated_bytes,
            lifetime: AllocationLifetime::default(),
        })
    }

    pub(super) fn wrapper_bytes() -> u64 {
        (size_of::<Self>() + size_of::<PreparedServingSnapshot>()) as u64 + 2 * arc_header_bytes()
    }
    pub(super) fn can_reduce_overlap(&self, next: &Self) -> bool {
        self.resident.is_some()
            || !Arc::ptr_eq(&self.window, &next.window)
            || self.fts.as_ref().map(Arc::as_ptr) != next.fts.as_ref().map(Arc::as_ptr)
            || !Arc::ptr_eq(&self.ranking.evidence, &next.ranking.evidence)
    }

    fn estimate(
        window: &PreparedWindowIndex,
        fts: Option<&PreparedFtsIndex>,
        ranking: &RankingEvidence,
        resident: Option<&PreparedResidentTerm>,
    ) -> u64 {
        Self::wrapper_bytes()
            .saturating_add(window.bytes)
            .saturating_add(ranking.bytes())
            .saturating_add(fts.map_or(0, |f| {
                f.prefix_bytes() + size_of::<PreparedFtsIndex>() as u64 + arc_header_bytes()
            }))
            .saturating_add(resident.map_or(0, |r| {
                r.foundation.bytes
                    + prepared_open_index_estimated_bytes(&r.open)
                    + r.term.as_str().len() as u64
            }))
    }

    fn without_term(&self) -> Result<Self, PreparedServingError> {
        Self::from_parts(
            self.window.clone(),
            self.fts.clone(),
            self.ranking.clone(),
            None,
        )
    }

    fn capture_term_open(
        &mut self,
        storage: &OperationalStorage,
        keys: &[TermCampusKey],
        isolate: bool,
    ) -> Result<(), PreparedServingError> {
        let mut changed = BTreeMap::new();
        let mut failures = BTreeSet::new();
        for key in keys {
            if let Some(state) = local_target_result(
                WindowOpenState::read(storage, key),
                key,
                isolate,
                &mut failures,
            )? && self.window.open.get(key) != Some(&state)
            {
                changed.insert(key.clone(), state);
            }
        }
        if !changed.is_empty() || !failures.is_empty() {
            let w = Arc::make_mut(&mut self.window);
            w.open.extend(changed);
            for key in failures {
                w.record_heavy_failure(&key, HeavyComponent::Open);
            }
            w.finish()?;
            self.resident_estimated_bytes = Self::estimate(
                &self.window,
                self.fts.as_deref(),
                &self.ranking,
                self.resident.as_ref(),
            );
        }
        Ok(())
    }

    fn refresh_fts(
        &mut self,
        storage: &OperationalStorage,
        previous: Option<&Self>,
        revision: u64,
        isolate: bool,
        cancellation: Option<&PreparedRebuildCancellation>,
        registry: &PreparedServingRegistry,
    ) -> Result<FtsVerification, PreparedServingError> {
        let allocations = &registry.allocations;
        if let Some(saved) = allocations.matching_ranking_capacity(&self.window, revision) {
            let worker_free = registry.dirty_state()?.worker.is_none();
            allocations.verify_ranking_capacity(saved, storage, worker_free)?;
        }
        let mut mask = RankingMask::default();
        let mut source = None;
        let mut observed_corpus = None;
        let mut mask_plan = None;
        let mut sized = false;
        let work = FtsWorkBudget::new(self, previous, allocations);
        let prepared = prepare_local_fts(
            &work,
            storage,
            previous.and_then(|s| s.fts.as_ref()),
            isolate,
            cancellation,
            |prefixes, report, index, healthy| {
                source = scan_digest(report);
                observed_corpus = report
                    .filter(|r| !r.has_unassigned_rows && r.failed_targets.is_empty())
                    .map(|r| corpus_digest(&r.signatures.corpus));
                mask.global = !healthy;
                if let Some(r) = report {
                    mask.incomplete = r.failed_targets.iter().any(|k| !self.window.covers(k));
                    mask.partitions.extend(
                        r.failed_targets
                            .iter()
                            .filter(|k| self.window.covers(k))
                            .cloned(),
                    );
                }
                if report.is_none_or(|r| r.has_unassigned_rows || !r.failed_targets.is_empty()) {
                    mask.incomplete |= previous.is_some_and(|old| old.window.incomplete_ranking);
                }
                if report.is_none_or(|r| r.has_unassigned_rows)
                    && let Some(old) = previous
                {
                    mask.partitions
                        .extend(old.window.fts_failed_targets.iter().cloned());
                }
                mask.catalogs = verify_ranking_catalogs(
                    storage,
                    &self.window.source.targets,
                    isolate,
                    cancellation,
                )?;
                mask_plan = self.window.ranking_mask(&mask)?;
                sized = true;
                let projection = RankingProjection::for_index(
                    &self.window,
                    previous,
                    report.map(|r| &r.signatures),
                    index,
                    prefixes,
                    healthy,
                );
                self.reserve_ranking(previous, allocations, mask_plan.as_ref(), &projection)?;
                self.apply_window_mask(mask_plan.take())
            },
        )
        .and_then(|(index, report)| {
            // A population/COMMIT error can make the newly built SQLite index unavailable.
            if !index.healthy() && !mask.global {
                mask.global = true;
                mask_plan = self.window.ranking_mask(&mask)?;
                sized = true;
                let projection = RankingProjection::for_index(
                    &self.window,
                    previous,
                    report.as_ref().map(|r| &r.signatures),
                    Some(&index),
                    index.prefix_bytes(),
                    false,
                );
                self.reserve_ranking(previous, allocations, mask_plan.as_ref(), &projection)?;
            }
            Ok((index, report))
        });
        let (index, report) = match prepared {
            Ok(result) => result,
            Err(error) => {
                let intrinsic = if let PreparedServingError::ResidentBudgetExceeded {
                    estimated_bytes,
                    ..
                } = &error
                {
                    Some(*estimated_bytes)
                } else {
                    None
                };
                let mut failure = error;
                if intrinsic.is_some() && !sized {
                    // Working memory alone cannot certify an intrinsic ranking rejection.
                    return Err(PreparedServingError::SnapshotRebuilding);
                }
                if intrinsic.is_some() {
                    let dormant = LocalRanking::default();
                    let directory = RankingProjection::directory(&dormant);
                    let mask_budget = if mask_plan.is_some() {
                        self.reserve_ranking(previous, allocations, mask_plan.as_ref(), &directory)
                    } else {
                        Ok(())
                    };
                    match mask_budget {
                        Ok(()) => {
                            // Only a verified directory and its component failure flags will be published.
                            if let Some(expected) = observed_corpus {
                                let mut check =
                                    check_fts_scan(cancellation, "prepared_fts_verification_scan");
                                let verified = recover_fts(
                                    storage
                                        .visit_all_course_fts_documents(|_| check())
                                        .map_err(Into::into),
                                    isolate,
                                    cancellation,
                                )?;
                                if verified.as_ref().map(corpus_digest) != Some(expected) {
                                    return Err(PreparedServingError::PublicationChanged);
                                }
                            } else {
                                verify_scan_stamp(storage, source, isolate, cancellation)?;
                            }
                            if verify_ranking_catalogs(
                                storage,
                                &self.window.source.targets,
                                isolate,
                                cancellation,
                            )? != mask.catalogs
                            {
                                return Err(PreparedServingError::PublicationChanged);
                            }
                            self.apply_window_mask(mask_plan.take())?;
                        }
                        Err(e) => failure = e,
                    }
                }
                if matches!(failure, PreparedServingError::TermDrainRequired)
                    && mask_plan.is_some()
                    && previous.is_some_and(|old| {
                        Arc::ptr_eq(&old.window.payload, &self.window.payload)
                            && !old.window.has_ranking_mask(&mask)
                    })
                {
                    return Err(PreparedServingError::FtsMaskRetirementRequired {
                        failed: mask.global,
                        incomplete: mask.incomplete,
                        targets: mask.partitions,
                        catalogs: mask.catalogs,
                        revision,
                        scan_stamp: source,
                    });
                }
                if let PreparedServingError::ResidentBudgetExceeded {
                    estimated_bytes, ..
                } = failure
                    && intrinsic == Some(estimated_bytes)
                {
                    *allocations
                        .ranking_rejection
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = Some(RankingCapacityRejection {
                        window_digest: window_digest(&self.window),
                        window_bytes: self.window.bytes,
                        corpus_digest: observed_corpus,
                        revision,
                        bytes: estimated_bytes,
                    });
                }
                return Err(failure);
            }
        };
        self.apply_window_mask(mask_plan)?;
        let signatures = report.as_ref().map(|r| &r.signatures);
        let reuse_evidence = previous.filter(|s| {
            s.ranking.targets == self.window.source.targets
                && s.ranking.signatures.as_ref() == signatures
        });
        let (signatures, health) = report
            .map(|r| (r.signatures, (r.has_unassigned_rows, r.failed_targets)))
            .unzip();
        self.ranking = LocalRanking {
            revision,
            needs_verification: false,
            evidence: if let Some(old) = reuse_evidence {
                old.ranking.evidence.clone()
            } else {
                Arc::new(RankingEvidence {
                    targets: self.window.source.targets.clone(),
                    signatures,
                })
            },
        };
        self.fts = Some(index);
        self.resident_estimated_bytes = Self::estimate(
            &self.window,
            self.fts.as_deref(),
            &self.ranking,
            self.resident.as_ref(),
        );
        ensure_prepared_resident_budget(self.resident_estimated_bytes)?;
        *allocations
            .ranking_rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        Ok(FtsVerification {
            health,
            catalogs: mask.catalogs,
        })
    }

    fn apply_window_mask(
        &mut self,
        plan: Option<window_summary::WindowMask>,
    ) -> Result<(), PreparedServingError> {
        if let Some(p) = plan {
            // Release the builder's unmasked window before filtering its shared payload.
            self.window = Arc::new(p.window);
            Arc::get_mut(&mut self.window)
                .expect("unpublished mask")
                .finish()?;
            self.resident_estimated_bytes = Self::estimate(
                &self.window,
                self.fts.as_deref(),
                &self.ranking,
                self.resident.as_ref(),
            );
        }
        Ok(())
    }

    fn reserve_ranking(
        &self,
        previous: Option<&Self>,
        allocations: &LocalAllocations,
        plan: Option<&window_summary::WindowMask>,
        projection: &RankingProjection<'_>,
    ) -> Result<(), PreparedServingError> {
        let mut pair = LiveLocalBytes::default();
        let mut live = allocations.retained();
        if let Some(old) = previous {
            pair.add(old);
            live.add(old);
        }
        ensure_prepared_resident_budget(projection.peak(
            &LiveLocalBytes::default(),
            &self.window,
            plan,
        ))?;
        if projection.peak(&pair, &self.window, plan) > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
            if let Some(old) = previous {
                if !Arc::ptr_eq(&self.window, &old.window)
                    && !Arc::ptr_eq(&self.window.payload, &old.window.payload)
                {
                    return Err(PreparedServingError::RankingDirectoryRequired);
                }
                if old.resident.is_some()
                    || old.fts.is_some()
                    || old.ranking.signatures.is_some()
                    || (plan.is_some() && Arc::ptr_eq(&self.window.payload, &old.window.payload))
                {
                    return Err(PreparedServingError::TermDrainRequired);
                }
                if !Arc::ptr_eq(&self.window, &old.window) {
                    return Err(PreparedServingError::RankingDirectoryRequired);
                }
            }
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        if plan.is_some_and(|p| p.changes_payload)
            && (Arc::strong_count(&self.window) > 1 || Arc::strong_count(&self.window.payload) > 2)
        {
            // An unregistered builder/pin can still own the unmasked allocation.
            let credit = live.observe_window(&self.window);
            live.bytes = live
                .bytes
                .saturating_add(self.window.bytes.saturating_sub(credit));
        }
        if projection.peak(&live, &self.window, plan) > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        Ok(())
    }

    pub(super) fn ranking_matches(
        &self,
        storage: &OperationalStorage,
        cancellation: Option<&PreparedRebuildCancellation>,
    ) -> Result<bool, PreparedServingError> {
        let Some(signatures) = &self.ranking.signatures else {
            return Ok(false);
        };
        Ok(!self.window.fts_failed
            && !self.window.incomplete_ranking
            && self.window.fts_failed_targets.is_empty()
            && scan_fts(storage, None, cancellation, true, |_| Ok(()))? == *signatures)
    }

    pub(super) fn authoritative_matches(
        &self,
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
        target: Option<&TermCampusKey>,
        cancellation: &PreparedRebuildCancellation,
    ) -> Result<bool, PreparedServingError> {
        let window = &self.window;
        if window.rebuilding_discovery {
            return Ok(false);
        }
        let calendar = RutgersTermWindow::at(now, window.source.scope)?;
        let visible: BTreeSet<_> = calendar
            .visible_terms()
            .iter()
            .flat_map(|t| product_target_keys(t.term()))
            .collect();
        if let Some(key) = target {
            if window.unavailable_targets.contains(key)
                || visible.contains(key) != window.source.targets.contains_key(key)
            {
                return Ok(false);
            }
        } else {
            let published = storage.published_discovery_snapshot()?;
            to_catalog_discovery_response_v1(&published, &[], now)?;
            if window.fts_failed
                || !window.unavailable_targets.is_empty()
                || calendar.current_term() != &window.current_term
                || published.state != window.source.discovery
                || visible.iter().ne(window.source.targets.keys())
            {
                return Ok(false);
            }
        }
        let keys: Vec<_> = visible
            .iter()
            .filter(|key| target.is_none_or(|t| t == *key))
            .collect();
        let catalogs_match = storage.with_catalog_read(|read| {
            for key in &keys {
                check_prepared_rebuild_cancellation(Some(cancellation))?;
                let state = read.state(key)?;
                if state.complete.ready {
                    read.verify_publication(key, &state)?;
                }
                if window.source.targets.get(key) != Some(&PreparedWindowIndex::generation(&state))
                {
                    return Ok(false);
                }
                if let Some(r) = self.resident.as_ref().filter(|r| &r.term == key.term()) {
                    match (
                        state.complete.ready,
                        r.foundation.catalogs.get(key),
                        r.open.get(key),
                    ) {
                        (true, Some(entry), Some(overlay))
                            if entry.catalog.content_version.get()
                                == state.complete.catalog_content_version
                                && overlay.catalog_content_version
                                    == entry.catalog.content_version
                                && entry.matches_publication(&state)? => {}
                        (false, None, None) => {}
                        _ => return Ok(false),
                    }
                }
            }
            Ok::<_, PreparedServingError>(true)
        })?;
        if !catalogs_match {
            return Ok(false);
        }
        for key in keys {
            if target.is_none()
                && window.open.get(key) != Some(&WindowOpenState::read(storage, key)?)
            {
                return Ok(false);
            }
            if let Some(overlay) = self.resident.as_ref().and_then(|r| r.open.get(key))
                && !overlay.matches_batch(storage.open_batch_state(key)?.as_ref())
            {
                return Ok(false);
            }
        }
        if self.fts.is_none() {
            return Ok(!window.fts_failed);
        }
        if let Some(key) = target {
            return Ok(!window.fts_failed
                && self.ranking.signatures.as_ref().is_some()
                && scan_fts(storage, Some(key), Some(cancellation), false, |_| Ok(()))?
                    .by_target
                    .get(key)
                    == self
                        .ranking
                        .signatures
                        .as_ref()
                        .and_then(|s| s.by_target.get(key)));
        }
        self.ranking_matches(storage, Some(cancellation))
    }
}

// A detached directory has no serving wrappers or old selector/source/Open maps. Its
// cache is the same backing map that the replacement fills. On any unsuccessful exit
// the guard returns these inputs to the registry with admission still closed.
pub(super) struct DirectoryCarry {
    window: window_summary::WindowCheckpoint,
    fts: Option<Arc<PreparedFtsIndex>>,
    ranking: LocalRanking,
}
struct DirectoryHandoff<'a> {
    registry: &'a PreparedServingRegistry,
    carry: Option<DirectoryCarry>,
    working: Option<Arc<PreparedWindowIndex>>,
    publication: u64,
    revision: u64,
}
impl Drop for DirectoryHandoff<'_> {
    fn drop(&mut self) {
        if let Some(mut carry) = self.carry.take() {
            if let Some(w) = self.working.take() {
                carry.window.recover(w);
            }
            let mut dirty = self
                .registry
                .dirty
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            dirty.directory_retry = Some(carry);
            self.registry.notify_admission_changed(&dirty);
        }
    }
}
impl PreparedServingRegistry {
    fn checkout_directory(&self) -> Result<DirectoryHandoff<'_>, PreparedServingError> {
        let mut dirty = self.dirty_state()?;
        let carry = if let Some(retry) = dirty.directory_retry.take() {
            retry
        } else {
            let mut slot = self
                .current
                .write()
                .map_err(|_| PreparedServingError::RegistryUnavailable)?;
            let old = slot
                .as_ref()
                .and_then(|s| s.local())
                .ok_or(PreparedServingError::SupersededBuild)?;
            if !old.window.rebuilding_discovery {
                return Err(PreparedServingError::SupersededBuild);
            }
            if old.resident.is_some() {
                return Err(PreparedServingError::TermDrainRequired);
            }
            if Arc::strong_count(&old.window) != 1
                || Arc::weak_count(&old.window) != 0
                || Arc::strong_count(&old.window.payload) != 1
                || Arc::weak_count(&old.window.payload) != 0
            {
                return Err(PreparedServingError::LiveGenerationOverlap);
            }
            let mut old = self
                .allocations
                .take_exclusive_local(&mut slot, &mut dirty)?;
            let data = match window_summary::WindowCheckpoint::take(old.window) {
                Ok(data) => data,
                Err(window) => {
                    old.window = window;
                    let restored = Arc::new(PreparedServingSnapshot::local_snapshot(old));
                    let tracked = self.allocations.reserve(&restored, None, &[], true);
                    dirty.live_snapshots.push(Arc::downgrade(&restored));
                    advance_revision(&mut dirty.publication_id);
                    *slot = Some(restored);
                    self.notify_admission_changed(&dirty);
                    tracked?;
                    return Err(PreparedServingError::LiveGenerationOverlap);
                }
            };
            dirty.directory_closed = true;
            dirty.staged_revision = None;
            advance_revision(&mut dirty.publication_id);
            DirectoryCarry {
                window: data,
                fts: old.fts,
                ranking: old.ranking,
            }
        };
        Ok(DirectoryHandoff {
            registry: self,
            carry: Some(carry),
            working: None,
            publication: dirty.publication_id,
            revision: dirty.commit_revision,
        })
    }
}

#[derive(Clone, Default)]
struct LiveLocalBytes {
    snapshots: BTreeSet<*const PreparedLocalSnapshot>,
    discoveries: BTreeSet<*const window_summary::PreparedWindowDiscovery>,
    cache_maps: BTreeSet<*const BTreeMap<TermCampusKey, window_summary::CachedContent>>,
    windows: BTreeSet<*const PreparedWindowIndex>,
    contents: BTreeSet<*const bcsp_catalog::TargetDiscoveryContent>,
    indexes: BTreeSet<*const PreparedFtsIndex>,
    rankings: BTreeSet<*const RankingEvidence>,
    healthy_indexes: usize,
    foundations: BTreeSet<*const PreparedTermFoundation>,
    catalogs: BTreeSet<*const NormalizedCatalogV1>,
    dictionaries: BTreeSet<*const PreparedTargetDictionary>,
    corpora: BTreeSet<*const PreparedCatalogCorpus>,
    overlays: BTreeSet<*const PreparedQueryOpenOverlay>,
    bytes: u64,
}

#[derive(Clone, Default)]
pub(super) struct DirectoryReservation {
    current: LiveLocalBytes,
    live: LiveLocalBytes,
    retire: bool,
    resident: bool,
    checkpoint: bool,
    // Node storage is transferred into the replacement along with each reusable content Arc.
    cache_entries: BTreeMap<*const bcsp_catalog::TargetDiscoveryContent, u64>,
}

impl DirectoryReservation {
    fn new(
        registry: &PreparedServingRegistry,
        base: Option<&PreparedLocalSnapshot>,
        retire: bool,
    ) -> Self {
        let mut current = LiveLocalBytes::default();
        let mut live = registry.allocations.retained();
        if let Some(base) = base {
            current.add(base);
            live.add(base);
        }
        Self {
            current,
            live,
            retire: retire && base.is_some_and(|s| !s.window.rebuilding_discovery),
            resident: base.is_some_and(|s| s.resident.is_some()),
            checkpoint: base.is_some_and(|s| s.window.rebuilding_discovery),
            cache_entries: Default::default(),
        }
    }
    fn detached(registry: &PreparedServingRegistry, carry: &DirectoryCarry) -> Self {
        let mut s = Self::new(registry, None, false);
        s.resident = carry.fts.is_some() || carry.ranking.signatures.is_some();
        for set in [&mut s.current, &mut s.live] {
            if set.rankings.insert(Arc::as_ptr(&carry.ranking.evidence)) {
                set.bytes += carry.ranking.bytes();
            }
            if let Some(fts) = &carry.fts
                && set.indexes.insert(Arc::as_ptr(fts))
            {
                set.bytes +=
                    fts.prefix_bytes() + size_of::<PreparedFtsIndex>() as u64 + arc_header_bytes();
                if fts.healthy() {
                    if set.healthy_indexes > 0 {
                        set.bytes += PREPARED_SQLITE_CACHE_BYTE_BUDGET;
                    }
                    set.healthy_indexes += 1;
                }
            }
        }
        s
    }
    pub(super) fn with_cache(&self, cache: &window_summary::WindowCache) -> Self {
        let mut copy = self.clone();
        for (k, c) in cache.iter() {
            let ptr = Arc::as_ptr(&c.content);
            let entry = window_summary::cache_entry_bytes(k, &c.publication);
            copy.cache_entries.insert(ptr, entry);
            for set in [&mut copy.current, &mut copy.live] {
                set.bytes += entry;
                if set.contents.insert(ptr) {
                    set.bytes += c.bytes;
                }
            }
        }
        copy
    }
    pub(super) fn shared(
        &self,
        content: &Arc<bcsp_catalog::TargetDiscoveryContent>,
        bytes: u64,
    ) -> (u64, u64) {
        let ptr = Arc::as_ptr(content);
        let bytes = bytes + self.cache_entries.get(&ptr).copied().unwrap_or(0);
        (
            if self.current.contents.contains(&ptr) {
                bytes
            } else {
                0
            },
            if self.live.contents.contains(&ptr) {
                bytes
            } else {
                0
            },
        )
    }
    pub(super) fn window_credit(&self, w: &PreparedWindowIndex) -> (u64, u64) {
        let content = w.cache.values().fold((0, 0), |(a, b), c| {
            let (x, y) = self.shared(&c.content, c.bytes);
            (a + x, b + y)
        });
        let p = Arc::as_ptr(&w.payload);
        (
            if self.current.discoveries.contains(&p) {
                w.payload.bytes
            } else {
                content.0
                    + if self.current.cache_maps.contains(&w.cache.identity()) {
                        w.cache.map_bytes()
                    } else {
                        0
                    }
            },
            if self.live.discoveries.contains(&p) {
                w.payload.bytes
            } else {
                content.1
                    + if self.live.cache_maps.contains(&w.cache.identity()) {
                        w.cache.map_bytes()
                    } else {
                        0
                    }
            },
        )
    }
    pub(super) fn check(
        &self,
        bytes: u64,
        shared: (u64, u64),
        discard: impl FnOnce() -> BTreeSet<TermCampusKey>,
    ) -> Result<(), PreparedServingError> {
        self.check_working(
            bytes.saturating_add(PreparedLocalSnapshot::wrapper_bytes()),
            shared,
            discard,
        )
    }
    pub(super) fn check_working(
        &self,
        alone: u64,
        shared: (u64, u64),
        discard: impl FnOnce() -> BTreeSet<TermCampusKey>,
    ) -> Result<(), PreparedServingError> {
        ensure_prepared_resident_budget(alone)?;
        if self
            .current
            .bytes
            .saturating_add(alone.saturating_sub(shared.0))
            > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
        {
            return Err(if self.retire {
                PreparedServingError::DirectoryRetirementRequired { discard: discard() }
            } else if self.resident {
                PreparedServingError::TermDrainRequired
            } else if self.checkpoint {
                PreparedServingError::CheckpointHandoffRequired
            } else {
                PreparedServingError::LiveGenerationOverlap
            });
        }
        if self
            .live
            .bytes
            .saturating_add(alone.saturating_sub(shared.1))
            > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
        {
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        Ok(())
    }
}

impl LiveLocalBytes {
    fn add_catalog(&mut self, entry: &PreparedTargetCatalog) {
        if self.catalogs.insert(Arc::as_ptr(&entry.catalog)) {
            self.bytes = self
                .bytes
                .saturating_add(entry.catalog_json_bytes.saturating_mul(4) + arc_header_bytes());
        }
        if self.dictionaries.insert(Arc::as_ptr(&entry.dictionary)) {
            self.bytes = self
                .bytes
                .saturating_add(entry.dictionary_estimated_bytes + arc_header_bytes());
        }
    }

    fn observe_window(&mut self, window: &Arc<PreparedWindowIndex>) -> u64 {
        if !self.windows.insert(Arc::as_ptr(window)) {
            return window.bytes;
        }
        if !self.discoveries.insert(Arc::as_ptr(&window.payload)) {
            return window.payload.bytes;
        }
        let mut shared = if self.cache_maps.insert(window.cache.identity()) {
            0
        } else {
            window.cache.map_bytes()
        };
        for cached in window.cache.values() {
            if !self.contents.insert(Arc::as_ptr(&cached.content)) {
                shared += cached.bytes;
            }
        }
        shared
    }

    fn add(&mut self, snapshot: &PreparedLocalSnapshot) {
        if !self.snapshots.insert(snapshot) {
            return;
        }
        let mut bytes = snapshot.resident_estimated_bytes;
        if !self
            .rankings
            .insert(Arc::as_ptr(&snapshot.ranking.evidence))
        {
            bytes = bytes.saturating_sub(snapshot.ranking.bytes());
        }
        bytes = bytes.saturating_sub(self.observe_window(&snapshot.window));
        if let Some(fts) = &snapshot.fts {
            if !self.indexes.insert(Arc::as_ptr(fts)) {
                bytes = bytes.saturating_sub(
                    fts.prefix_bytes() + size_of::<PreparedFtsIndex>() as u64 + arc_header_bytes(),
                );
            } else if fts.healthy() {
                self.healthy_indexes += 1;
                if self.healthy_indexes > 1 {
                    // Only healthy indexes have a resident SQLite page cache.
                    bytes = bytes.saturating_add(PREPARED_SQLITE_CACHE_BYTE_BUDGET);
                }
            }
        }
        if let Some(r) = &snapshot.resident {
            if self.foundations.insert(Arc::as_ptr(&r.foundation)) {
                for entry in r.foundation.catalogs.values() {
                    bytes = bytes.saturating_sub(
                        entry.catalog_json_bytes.saturating_mul(4)
                            + entry.dictionary_estimated_bytes
                            + 2 * arc_header_bytes(),
                    );
                    self.add_catalog(entry);
                }
                if let Some(corpus) = &r.foundation.corpus
                    && !self.corpora.insert(Arc::as_ptr(corpus))
                {
                    bytes =
                        bytes.saturating_sub(corpus.index_estimated_bytes() + arc_header_bytes());
                }
            } else {
                bytes = bytes.saturating_sub(r.foundation.bytes);
            }
            for o in r.open.values() {
                if let Some(index) = &o.execution
                    && !self.overlays.insert(Arc::as_ptr(index))
                {
                    bytes = bytes.saturating_sub(o.execution_bytes + arc_header_bytes());
                }
            }
        }
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

pub(super) fn live_resident_peak<'a>(
    snapshots: impl Iterator<Item = &'a PreparedServingSnapshot>,
) -> u64 {
    let mut local = LiveLocalBytes::default();
    let eager = eager_resident_peak(snapshots.filter_map(|s| match &s.0 {
        SnapshotData::Local(s) => {
            local.add(s);
            None
        }
        SnapshotData::Eager(s) => Some(s),
    }));
    eager.saturating_add(local.bytes)
}

impl PreparedServingRegistry {
    pub fn for_runtime(runtime: ServiceRuntimeV1) -> Self {
        let policy = match runtime {
            ServiceRuntimeV1::Local => PreparedResidencyPolicy::RequestedTerm,
            ServiceRuntimeV1::Public => PreparedResidencyPolicy::EagerWindow,
        };
        Self {
            policy,
            ..Self::default()
        }
    }

    pub fn residency_metrics(&self) -> Result<PreparedResidencyMetrics, PreparedServingError> {
        let current = self
            .current
            .read()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        Ok(PreparedResidencyMetrics {
            term_builds_started: self.builds_started.load(Ordering::Relaxed),
            term_builds_published: self.builds_published.load(Ordering::Relaxed),
            resident_estimated_bytes: current.as_ref().map_or(0, |s| s.resident_estimated_bytes()),
            peak_estimated_bytes: self.allocations.peak_bytes.load(Ordering::Relaxed),
            budget_rejections: self.allocations.budget_rejections.load(Ordering::Relaxed),
        })
    }

    pub(super) fn dirty_state(
        &self,
    ) -> Result<MutexGuard<'_, PreparedDirtyState>, PreparedServingError> {
        self.dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)
    }

    // Both mutexes serialize builders. A panic drops the unpublished candidate.
    fn writer(&self) -> MutexGuard<'_, ()> {
        self.allocations
            .writer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn local_rebuild(&self) -> MutexGuard<'_, ()> {
        self.rebuild
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(super) fn count_budget<T>(
        &self,
        result: Result<T, PreparedServingError>,
    ) -> Result<T, PreparedServingError> {
        self.allocations.count_budget(result)
    }
}

pub(super) fn local_target_result<T>(
    result: Result<T, PreparedServingError>,
    key: &TermCampusKey,
    isolate: bool,
    unavailable: &mut BTreeSet<TermCampusKey>,
) -> Result<Option<T>, PreparedServingError> {
    match result {
        Err(error) if isolate && error.is_source_integrity_failure() => {
            tracing::warn!(target:"bcsp_prepared_serving", ?key, ?error, "Catalog target excluded until verified");
            unavailable.insert(key.clone());
            Ok(None)
        }
        other => other.map(Some),
    }
}

fn with_reader<S: crate::ProductStorageAccess, T>(
    access: &S,
    read: impl FnOnce(&mut OperationalStorage) -> Result<T, PreparedServingError>,
) -> Result<T, PreparedServingError> {
    let mut storage = access
        .lock_operational()
        .map_err(|_| PreparedServingError::StorageAccessUnavailable)?;
    if let Some(mut reader) = storage.open_prepared_snapshot_reader()? {
        drop(storage);
        read(&mut reader)
    } else {
        read(&mut storage)
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct TermRevision {
    term: TermId,
    selection: u64,
    worker: u64,
    selector: u64,
    ranking: u64,
    fts_health: u64,
    targets: Vec<(u64, u64)>,
}

impl TermRevision {
    fn capture(dirty: &PreparedDirtyState, term: &TermId) -> Self {
        Self {
            term: term.clone(),
            selection: dirty.selection_epoch,
            worker: dirty.worker_generation,
            selector: dirty.selector_revision,
            ranking: dirty.ranking_revision,
            fts_health: dirty.fts_revision,
            targets: product_target_keys(term)
                .iter()
                .map(|k| {
                    (
                        dirty.target_catalog_revisions.get(k).copied().unwrap_or(0),
                        dirty.target_open_revisions.get(k).copied().unwrap_or(0),
                    )
                })
                .collect(),
        }
    }
    pub(super) fn matches(&self, dirty: &PreparedDirtyState) -> bool {
        *self == Self::capture(dirty, &self.term)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct OpenRevision {
    worker: u64,
    selection: u64,
    selector: u64,
    targets: BTreeMap<TermCampusKey, (u64, u64)>,
}

impl OpenRevision {
    pub(super) fn carry_pending(&self, dirty: &mut PreparedDirtyState) {
        for (key, (_, observed)) in &self.targets {
            if dirty.open_epochs.contains_key(key)
                && dirty.target_open_revisions.get(key).copied().unwrap_or(0) != *observed
            {
                dirty.refresh_open_metadata.insert(key.clone());
            }
        }
    }

    fn capture<'a>(
        dirty: &PreparedDirtyState,
        keys: impl Iterator<Item = &'a TermCampusKey>,
    ) -> Self {
        Self {
            worker: dirty.worker_generation,
            selection: dirty.selection_epoch,
            selector: dirty.selector_revision,
            targets: keys
                .map(|k| {
                    (
                        k.clone(),
                        (
                            dirty.target_catalog_revisions.get(k).copied().unwrap_or(0),
                            dirty.target_open_revisions.get(k).copied().unwrap_or(0),
                        ),
                    )
                })
                .collect(),
        }
    }
    pub(super) fn matches(&self, dirty: &PreparedDirtyState) -> bool {
        *self == Self::capture(dirty, self.targets.keys())
    }
}

impl PreparedDirtyState {
    fn query_recovery_needed(
        &self,
        s: &PreparedServingSnapshot,
        keys: &[TermCampusKey],
        read: PreparedRead,
    ) -> bool {
        let Some(term) = keys.first().map(TermCampusKey::term) else {
            return false;
        };
        if self.worker.is_some()
            || keys
                .iter()
                .any(|k| k.term() != term || !is_product_campus(k.campus().as_str()))
            || admission_blocked_for(self, Some(s), Some(keys), read, Some(term))
        {
            return false;
        }
        self.full_epochs.values().any(|ticket| {
            ticket.automatic
                && ticket.phase == DirtyPhase::Committed
                && match &ticket.scope {
                    CatalogScope::HeavyTarget(_) => false,
                    CatalogScope::Target(k) => {
                        keys.contains(k) && s.unavailable_targets().contains(k)
                    }
                    CatalogScope::Fts => {
                        !s.fts_healthy()
                            && matches!(
                                read,
                                PreparedRead::KeywordDictionary | PreparedRead::KeywordSearch
                            )
                    }
                    CatalogScope::Discovery => false,
                }
        })
    }

    fn recoveries(&self, worker: bool, include: impl Fn(&CatalogScope) -> bool) -> BTreeSet<u64> {
        self.full_epochs
            .iter()
            .filter(|(_, t)| {
                t.recovery
                    && (worker || t.automatic)
                    && t.phase == DirtyPhase::Committed
                    && include(&t.scope)
            })
            .map(|(id, _)| *id)
            .collect()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct CapacityStamp {
    selector_observation: Option<bcsp_contracts::TraceId>,
    directory_bytes: u64,
    pending_ranking: Option<u64>,
    prefix: Option<String>,
    window_term: TermId,
    partitions: Vec<Option<bcsp_operational_storage::CourseFtsCorpusSignature>>,
    targets: Vec<(
        Option<FoundationCatalogGeneration>,
        Option<WindowOpenState>,
        u64,
    )>,
}

impl CapacityStamp {
    pub(super) fn capture(
        dirty: &PreparedDirtyState,
        local: &PreparedLocalSnapshot,
        term: &TermId,
    ) -> Self {
        Self {
            selector_observation: local.window.source.discovery.last_attempt_observation_id,
            directory_bytes: local.window.bytes,
            pending_ranking: (local.ranking.revision != dirty.ranking_revision)
                .then_some(dirty.ranking_revision),
            prefix: local
                .ranking
                .signatures
                .as_ref()
                .map(|s| s.corpus.sha256.clone()),
            window_term: local.window.current_term.clone(),
            partitions: product_target_keys(term)
                .iter()
                .map(|k| local.ranking.partition(k).cloned())
                .collect(),
            targets: product_target_keys(term)
                .iter()
                .map(|k| {
                    (
                        local.window.source.targets.get(k).cloned(),
                        local.window.open.get(k).cloned(),
                        dirty.target_open_revisions.get(k).copied().unwrap_or(0),
                    )
                })
                .collect(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ResidentSource {
    catalog: Option<FoundationCatalogGeneration>,
    open: Option<WindowOpenState>,
    partition: Option<bcsp_operational_storage::CourseFtsCorpusSignature>,
    ready: bool,
}

#[derive(Clone)]
pub(super) struct RetiredTermEstimate {
    term: TermId,
    bytes: u64,
    fts_failed: bool,
    targets: Vec<ResidentSource>,
}

impl RetiredTermEstimate {
    fn sources(local: &PreparedLocalSnapshot, term: &TermId) -> Vec<ResidentSource> {
        let window = &local.window;
        product_target_keys(term)
            .iter()
            .map(|key| ResidentSource {
                catalog: window.source.targets.get(key).cloned(),
                open: window.open.get(key).cloned(),
                partition: local
                    .ranking
                    .signatures
                    .as_ref()
                    .and_then(|s| s.by_target.get(key))
                    .cloned(),
                ready: window.is_ready(key),
            })
            .collect()
    }
    pub(super) fn capture(old: &PreparedLocalSnapshot) -> Option<Self> {
        let term = old.resident.as_ref()?.term.clone();
        Some(Self {
            bytes: old.resident_estimated_bytes - old.without_term().ok()?.resident_estimated_bytes,
            targets: Self::sources(old, &term),
            fts_failed: old.window.fts_failed,
            term,
        })
    }
    fn intrinsic_rejection(&self, directory: &PreparedLocalSnapshot) -> Option<(TermId, u64)> {
        let bytes = directory
            .resident_estimated_bytes
            .saturating_add(self.bytes);
        (bytes > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
            && self.fts_failed == directory.window.fts_failed
            && self.targets == Self::sources(directory, &self.term))
        .then(|| (self.term.clone(), bytes))
    }
}

pub(super) struct CapacityRejection {
    pub(super) probe: Option<ProbeCapacity>,
    pub stamp: CapacityStamp,
    pub bytes: u64,
}

#[derive(Clone)]
pub(super) struct ProbeCapacity {
    stamp: CapacityStamp,
    bytes: u64,
    directory_bytes: u64,
}
impl CapacityStamp {
    fn same_sources(&self, other: &Self) -> bool {
        self.selector_observation == other.selector_observation
            && self.pending_ranking == other.pending_ranking
            && self.prefix == other.prefix
            && self.window_term == other.window_term
            && self.targets == other.targets
    }
}
impl ProbeCapacity {
    fn at_directory(&self, stamp: CapacityStamp, directory_bytes: u64) -> Option<Self> {
        // A disjoint Catalog can replace the global ranking or resize the selector. The measured
        // term contribution remains valid only for the identical term inputs and partitions.
        if stamp.targets != self.stamp.targets
            || stamp.partitions != self.stamp.partitions
            || stamp.pending_ranking.is_some()
            || self.stamp.pending_ranking.is_some()
        {
            return None;
        }
        let bytes = self
            .bytes
            .saturating_sub(self.directory_bytes)
            .saturating_add(directory_bytes);
        (bytes > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET).then_some(Self {
            stamp,
            bytes,
            directory_bytes,
        })
    }
}

impl ComponentVerification {
    pub(super) fn publish_probe_capacity(
        &self,
        dirty: &mut PreparedDirtyState,
        local: &PreparedLocalSnapshot,
        allocations: &LocalAllocations,
    ) {
        for (term, probe) in &self.probe_capacity {
            if probe.bytes <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
                continue;
            }
            let stamp = CapacityStamp::capture(dirty, local, term);
            // A masked directory may be smaller than the ready directory used by the probe.
            // Keep both identities only for the very same publication and ranking input.
            if !stamp.same_sources(&probe.stamp) {
                continue;
            }
            let at_publication = probe
                .bytes
                .saturating_sub(probe.directory_bytes)
                .saturating_add(PreparedLocalSnapshot::estimate(
                    &local.window,
                    local.fts.as_deref(),
                    &local.ranking,
                    None,
                ));
            let (stamp, bytes) = if at_publication > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
                (stamp, at_publication)
            } else {
                (probe.stamp.clone(), probe.bytes)
            };
            let previous = dirty
                .capacity
                .get(term)
                .is_some_and(|r| r.stamp == stamp && r.bytes == bytes);
            if !previous && self.new_probe_rejections.contains(term) {
                allocations
                    .budget_rejections
                    .fetch_add(1, Ordering::Relaxed);
            }
            dirty.capacity.insert(
                term.clone(),
                CapacityRejection {
                    stamp,
                    probe: Some(probe.clone()),
                    bytes,
                },
            );
        }
    }
}

impl PreparedDirtyState {
    pub(super) fn check_capacity(
        &self,
        local: &PreparedLocalSnapshot,
        term: &TermId,
    ) -> Result<(), PreparedServingError> {
        if let Some(rejected) = self.capacity.get(term) {
            let stamp = CapacityStamp::capture(self, local, term);
            if stamp == rejected.stamp {
                return ensure_prepared_resident_budget(rejected.bytes);
            }
            if let Some(probe) = rejected.probe.as_ref().filter(|p| p.stamp == stamp) {
                return ensure_prepared_resident_budget(probe.bytes);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct LocalBuilder<'a, C, P> {
    pub registry: &'a PreparedServingRegistry,
    pub runtime: &'a SharedRuntimeContext<C, P>,
    pub open_runtime: &'a OpenRuntimeSnapshotRegistry,
    pub cancellation: Option<&'a PreparedRebuildCancellation>,
    pub isolate: bool,
}

// The logical writer owns these three estimates through construction. Shared pointers are
// charged once in each union, and an overlap can never become an intrinsic capacity rejection.
struct BuildBudget {
    alone: LiveLocalBytes,
    pair: LiveLocalBytes,
    live: LiveLocalBytes,
    can_drain: bool,
    _owners: Vec<Arc<PreparedLocalSnapshot>>,
}
impl BuildBudget {
    fn new(
        allocations: &LocalAllocations,
        candidate: &PreparedLocalSnapshot,
        base: Option<&PreparedLocalSnapshot>,
    ) -> Self {
        let mut owners = Vec::new();
        let mut live = LiveLocalBytes::default();
        allocations
            .live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|w| {
                if let Some(s) = w.upgrade() {
                    live.add(&s);
                    owners.push(s);
                    true
                } else {
                    false
                }
            });
        let mut result = Self {
            alone: LiveLocalBytes::default(),
            pair: LiveLocalBytes::default(),
            live,
            can_drain: base.is_some_and(|s| s.can_reduce_overlap(candidate)),
            _owners: owners,
        };
        if let Some(base) = base {
            result.pair.add(base);
        }
        for set in [&mut result.alone, &mut result.pair, &mut result.live] {
            set.add(candidate);
        }
        result
    }
    fn for_term(
        registry: &PreparedServingRegistry,
        candidate: &PreparedLocalSnapshot,
        previous: Option<&PreparedLocalSnapshot>,
        reclaim_wrapper: bool,
    ) -> Self {
        let mut budget = Self::new(&registry.allocations, candidate, previous);
        if reclaim_wrapper {
            // All built components are charged immediately. The new Arc wrappers are allocated
            // only after the registry has relinquished its exclusive directory at publication.
            budget.pair.bytes -= PreparedLocalSnapshot::wrapper_bytes();
            budget.live.bytes -= PreparedLocalSnapshot::wrapper_bytes();
        }
        budget
    }
    fn reserve(
        &self,
        additional: impl Fn(&LiveLocalBytes) -> u64,
    ) -> Result<(), PreparedServingError> {
        let estimate = |set: &LiveLocalBytes| set.bytes.saturating_add(additional(set));
        ensure_prepared_resident_budget(estimate(&self.alone))?;
        let pair = estimate(&self.pair);
        if pair > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
            if self.can_drain {
                return Err(PreparedServingError::TermDrainRequired);
            }
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        if estimate(&self.live) > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        Ok(())
    }
    fn charge(
        &mut self,
        additional: impl Fn(&LiveLocalBytes) -> u64,
    ) -> Result<(), PreparedServingError> {
        self.reserve(&additional)?;
        for set in [&mut self.alone, &mut self.pair, &mut self.live] {
            set.bytes = set.bytes.saturating_add(additional(set));
        }
        Ok(())
    }
    fn catalog(
        &self,
        key: &TermCampusKey,
        bytes: u64,
        shared: Option<&Arc<NormalizedCatalogV1>>,
        dict: u64,
        shared_dict: Option<&Arc<PreparedTargetDictionary>>,
    ) -> Result<(), PreparedServingError> {
        self.reserve(|s| {
            let cat = if shared.is_some_and(|v| s.catalogs.contains(&Arc::as_ptr(v))) {
                0
            } else {
                bytes.saturating_mul(4) + arc_header_bytes()
            };
            let dict = if shared_dict.is_some_and(|v| s.dictionaries.contains(&Arc::as_ptr(v))) {
                0
            } else {
                dict + arc_header_bytes()
            };
            Self::entry_bytes(key)
                .saturating_add(cat)
                .saturating_add(dict)
        })
    }
    fn entry_bytes(key: &TermCampusKey) -> u64 {
        key_bytes(key) + size_of::<PreparedTargetCatalog>() as u64
    }
    fn add_entry(
        &mut self,
        key: &TermCampusKey,
        e: &PreparedTargetCatalog,
    ) -> Result<(), PreparedServingError> {
        self.catalog(
            key,
            e.catalog_json_bytes,
            Some(&e.catalog),
            e.dictionary_estimated_bytes,
            Some(&e.dictionary),
        )?;
        for s in [&mut self.alone, &mut self.pair, &mut self.live] {
            s.bytes = s.bytes.saturating_add(Self::entry_bytes(key));
            s.add_catalog(e);
        }
        Ok(())
    }
    fn overlay(
        &self,
        key: &TermCampusKey,
        bytes: u64,
        shared: Option<&Arc<PreparedQueryOpenOverlay>>,
    ) -> Result<(), PreparedServingError> {
        self.reserve(|s| {
            overlay_container_bytes(key)
                + if shared.is_some_and(|v| s.overlays.contains(&Arc::as_ptr(v))) {
                    0
                } else {
                    bytes + arc_header_bytes()
                }
        })
    }
    fn add_overlay(
        &mut self,
        key: &TermCampusKey,
        o: &PreparedOpenOverlay,
    ) -> Result<(), PreparedServingError> {
        self.overlay(key, o.execution_bytes, o.execution.as_ref())?;
        for s in [&mut self.alone, &mut self.pair, &mut self.live] {
            s.bytes += overlay_container_bytes(key);
            if let Some(v) = &o.execution
                && s.overlays.insert(Arc::as_ptr(v))
            {
                s.bytes += o.execution_bytes + arc_header_bytes();
            }
        }
        Ok(())
    }
}

fn overlay_container_bytes(key: &TermCampusKey) -> u64 {
    key_bytes(key) + size_of::<PreparedOpenOverlay>() as u64
}

// Count the escaped wire data, including the identities repeated in parent/child lists.
// Structured arrays can expand into knowledge records and derived text (e.g. comments).
fn catalog_json_upper(raw: &PublishedCatalogSnapshot) -> Result<u64, PreparedServingError> {
    fn array_members(value: &serde_json::Value) -> u64 {
        match value {
            serde_json::Value::Array(items) => {
                items.len() as u64 + items.iter().map(array_members).sum::<u64>()
            }
            serde_json::Value::Object(fields) => fields.values().map(array_members).sum(),
            _ => 0,
        }
    }
    fn facts(value: &serde_json::Value) -> Result<u64, PreparedServingError> {
        let mut n = serialized_bytes(value)?;
        if let Some(fields) = value.as_object() {
            for list in fields.values().filter(|v| v.is_array() || v.is_object()) {
                n = n
                    .saturating_add(3 * serialized_bytes(list)?)
                    .saturating_add(1024 * array_members(list));
            }
        }
        Ok(n)
    }
    let publication = bcsp_catalog::to_catalog_refresh_observation_v1(&raw.publication)?;
    let mut n = 2048
        + serialized_bytes(&(&raw.target, raw.content_version, publication))?
        + serialized_bytes(&raw.target)?;
    for g in &raw.snapshot.course_groups {
        n += 512 + serialized_bytes(&g.key)?;
    }
    for v in &raw.snapshot.course_variants {
        n += 4096 + 2 * serialized_bytes(&v.key)? + facts(&v.canonical_facts)?;
    }
    for s in &raw.snapshot.sections {
        n += 4096
            + 2 * serialized_bytes(&s.key)?
            + serialized_bytes(&s.variant_key)?
            + facts(&s.canonical_facts)?;
    }
    for o in &raw.snapshot.occurrences {
        n +=
            2048 + 2 * serialized_bytes(&(&o.section_key, o.ordinal))? + facts(&o.canonical_facts)?;
    }
    Ok(n)
}

// Count the normalized wire representation using borrowed facts. The production Catalog
// projector still performs all integrity checks after this reservation. Even a single
// oversized section or meeting can therefore be rejected without constructing its DTO.
mod catalog_size {
    use super::*;
    use bcsp_contracts::{CatalogFieldKnowledge as Knowledge, CatalogUnknownReason as Unknown};
    use bcsp_operational_storage::{StoredCourseVariant, StoredOccurrence, StoredSection};
    use serde::Serialize;
    use serde_json::Value;

    type Size = Result<u64, PreparedServingError>;

    const VARIANT_TEXT: &[(&str, &str)] = &[
        ("title", "title"),
        ("expandedTitle", "expandedTitle"),
        ("courseDescription", "description"),
        ("courseNotes", "notes"),
        ("subjectGroupNotes", "subjectGroupNotes"),
        ("subjectNotes", "subjectNotes"),
        ("unitNotes", "unitNotes"),
        ("synopsisUrl", "synopsisUrl"),
        ("preReqNotes", "prerequisiteNotes"),
        ("level", "level"),
        ("subject", "subjectCode"),
        ("subjectDescription", "subjectDescription"),
        ("courseNumber", "courseNumber"),
        ("supplementCode", "supplementCode"),
        ("offeringUnitCode", "offeringUnit"),
        ("offeringUnitTitle", "offeringUnitTitle"),
    ];
    const SECTION_TEXT: &[(&str, &str)] = &[
        ("number", "sectionNumber"),
        ("subtitle", "subtitle"),
        ("subtopic", "subtopic"),
        ("sectionNotes", "sectionNotes"),
        ("sessionDates", "sessionDates"),
        ("sessionDatePrintIndicator", "sessionDatePrintIndicator"),
        ("crossListedSectionType", "crossListedSectionType"),
        ("sectionCourseType", "rawSectionCourseType"),
        ("examCode", "examCode"),
        ("examCodeText", "examCodeText"),
        ("specialPermissionAddCode", "specialPermissionAddCode"),
        (
            "specialPermissionAddCodeDescription",
            "specialPermissionAddDescription",
        ),
        ("specialPermissionDropCode", "specialPermissionDropCode"),
        (
            "specialPermissionDropCodeDescription",
            "specialPermissionDropDescription",
        ),
        ("sectionEligibility", "eligibilityText"),
        ("openToText", "openToText"),
    ];
    const MEETING_TEXT: &[(&str, &str)] = &[
        ("meetingModeCode", "rawCode"),
        ("meetingModeDesc", "rawDescription"),
        ("meetingDay", "rawDay"),
        ("startTimeMilitary", "rawStartTime"),
        ("endTimeMilitary", "rawEndTime"),
        ("campusLocation", "campus"),
        ("campusName", "campusName"),
        ("buildingCode", "building"),
        ("roomNumber", "room"),
    ];

    fn strings(facts: &Value, names: &[(&str, &str)], trim: bool) -> Size {
        names
            .iter()
            .filter_map(|(k, _)| facts.get(k)?.as_str())
            .try_fold(0u64, |n, v| {
                Ok(n + serialized_bytes(&if trim { v.trim() } else { v })?)
            })
    }
    pub(super) fn scalar_floor(raw: &PublishedCatalogSnapshot) -> Size {
        let mut n = 0;
        for v in &raw.snapshot.course_variants {
            n += strings(&v.canonical_facts, VARIANT_TEXT, false)?;
        }
        for s in &raw.snapshot.sections {
            n += strings(&s.canonical_facts, SECTION_TEXT, true)?;
        }
        for o in &raw.snapshot.occurrences {
            n += strings(&o.canonical_facts, MEETING_TEXT, false)?;
        }
        Ok(n)
    }

    // A nonempty JSON object starts with '{'. For each ASCII field name, count both
    // quotes, the colon and one delimiter (the final delimiter is the closing brace).
    struct Record(u64);
    impl Record {
        fn new() -> Self {
            Self(1)
        }
        fn sized(&mut self, name: &str, bytes: u64) {
            self.0 += name.len() as u64 + 4 + bytes;
        }
        fn field<T: Serialize>(
            &mut self,
            name: &str,
            value: &T,
        ) -> Result<(), PreparedServingError> {
            self.sized(name, serialized_bytes(value)?);
            Ok(())
        }
        fn text(
            &mut self,
            facts: &Value,
            fields: &[(&str, &str)],
            trim: bool,
        ) -> Result<(), PreparedServingError> {
            for &(input, output) in fields {
                self.field(
                    output,
                    &knowledge(facts.get(input), |v| {
                        v.as_str().map(|s| if trim { s.trim() } else { s })
                    }),
                )?;
            }
            Ok(())
        }
    }

    fn knowledge<'a, T>(
        raw: Option<&'a Value>,
        get: impl FnOnce(&'a Value) -> Option<T>,
    ) -> Knowledge<T> {
        match raw {
            None => Knowledge::absent(),
            Some(Value::Null) => Knowledge::explicit_null(),
            Some(v) => get(v).map_or_else(
                || Knowledge::unknown(Unknown::Malformed),
                Knowledge::present,
            ),
        }
    }
    fn array<'a, T: Ord>(
        raw: Option<&'a Value>,
        item: impl Fn(&'a Value) -> Option<T>,
    ) -> Knowledge<BTreeSet<T>> {
        knowledge(raw, |v| v.as_array()?.iter().map(item).collect())
    }
    // Substitute a counted JSON value for the four bytes of a present null placeholder.
    fn known_bytes(raw: Option<&Value>, bytes: Option<u64>) -> Size {
        Ok(
            serialized_bytes(&knowledge(raw, |_| bytes.map(|_| ())))? + bytes.unwrap_or(0)
                - if bytes.is_some() { 4 } else { 0 },
        )
    }
    #[derive(Default, Clone, Copy)]
    struct ArrayBytes {
        members: u64,
        count: u64,
    }
    impl ArrayBytes {
        fn push(&mut self, n: u64) {
            self.members += n;
            self.count += 1;
        }
        fn bytes(self) -> u64 {
            2 + self.members + self.count.saturating_sub(1)
        }
    }

    fn variant_bytes(v: &StoredCourseVariant, sections: ArrayBytes) -> Size {
        let f = &v.canonical_facts;
        let mut r = Record::new();
        r.field("key", &v.key)?;
        r.text(f, VARIANT_TEXT, false)?;
        let prereq = match f.get("preReqNotes").and_then(Value::as_str) {
            None => "UNKNOWN",
            Some("") => "NONE_REPORTED",
            Some(_) => "HAS",
        };
        r.field("prerequisiteState", &prereq)?;
        let nested_text = |name, field| {
            let value = f.get(name);
            if value.is_some_and(|v| v.is_object() && v.get("$malformed").is_none()) {
                knowledge(value.and_then(|v| v.get(field)), Value::as_str)
            } else {
                knowledge(value, |_| None)
            }
        };
        r.field("schoolCode", &nested_text("school", "code"))?;
        let credits = f.get("creditsObject");
        if credits.is_none()
            || credits.is_some_and(|v| {
                v.is_object() && v.get("$malformed").is_none() && v.get("code").is_none()
            })
        {
            r.field(
                "credits",
                &knowledge(f.get("credits"), |v| v.as_number().map(ToString::to_string)),
            )?;
        } else {
            r.field("credits", &nested_text("creditsObject", "code"))?;
        }
        r.field(
            "campusLocations",
            &array(f.get("campusLocations"), |v| v.get("code")?.as_str()),
        )?;
        let core_code =
            |s: &str| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
        r.field(
            "coreCodes",
            &array(f.get("coreCodes"), |v| {
                [
                    v.as_str(),
                    v.get("coreCode").and_then(Value::as_str),
                    v.get("code").and_then(Value::as_str),
                ]
                .into_iter()
                .flatten()
                .map(str::trim)
                .find(|s| core_code(s))
            }),
        )?;
        r.sized("sectionKeys", sections.bytes());
        Ok(r.0)
    }
    fn code(v: &Value) -> Option<&str> {
        v.as_str()
            .or_else(|| v.get("code")?.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    fn joined<'a>(values: impl IntoIterator<Item = &'a str>) -> Size {
        let mut len = 2;
        for (i, value) in values.into_iter().enumerate() {
            len += serialized_bytes(&value)? - 2 + if i > 0 { 2 } else { 0 };
        }
        Ok(len)
    }
    fn use_structured(derived: Option<&Value>, empty: bool) -> bool {
        derived.is_none()
            || derived
                .and_then(Value::as_str)
                .is_some_and(|s| !empty || s.trim().is_empty())
    }
    #[derive(Ord, PartialOrd, Eq, PartialEq, Copy, Clone)]
    enum CommentText<'a> {
        Absent,
        Null,
        Malformed,
        Text(&'a str),
    }
    impl<'a> CommentText<'a> {
        fn read(v: Option<&'a Value>) -> Self {
            match v {
                None => Self::Absent,
                Some(Value::Null) => Self::Null,
                Some(Value::String(s)) => Self::Text(s.trim()),
                Some(_) => Self::Malformed,
            }
        }
        fn knowledge(self) -> Knowledge<&'a str> {
            match self {
                Self::Absent => Knowledge::absent(),
                Self::Null => Knowledge::explicit_null(),
                Self::Malformed => Knowledge::unknown(Unknown::Malformed),
                Self::Text(s) => Knowledge::present(s),
            }
        }
        fn nonempty(self) -> Option<&'a str> {
            match self {
                Self::Text(s) if !s.is_empty() => Some(s),
                _ => None,
            }
        }
    }
    fn comments(r: &mut Record, f: &Value) -> Result<(), PreparedServingError> {
        let raw = f.get("comments");
        let rows: Option<BTreeSet<_>> = raw.and_then(Value::as_array).and_then(|a| {
            a.iter()
                .map(|v| {
                    let (code, description) = if let Some(s) = v.as_str() {
                        (CommentText::Absent, CommentText::Text(s.trim()))
                    } else {
                        let obj = v.as_object()?;
                        (
                            CommentText::read(obj.get("code")),
                            CommentText::read(obj.get("description")),
                        )
                    };
                    (code.nonempty().is_some() || description.nonempty().is_some())
                        .then_some((code, description))
                })
                .collect()
        });
        let mut items = ArrayBytes::default();
        if let Some(rows) = &rows {
            for &(code, description) in rows {
                let mut item = Record::new();
                item.field("code", &code.knowledge())?;
                item.field("description", &description.knowledge())?;
                items.push(item.0);
            }
        }
        r.sized(
            "comments",
            known_bytes(raw, rows.as_ref().map(|_| items.bytes()))?,
        );
        if let Some(rows) = rows.filter(|s| use_structured(f.get("commentsText"), s.is_empty())) {
            let n = joined(
                rows.into_iter()
                    .filter_map(|(c, d)| d.nonempty().or(c.nonempty())),
            )?;
            r.sized("commentsText", known_bytes(raw, Some(n))?);
        } else {
            r.text(f, &[("commentsText", "commentsText")], true)?;
        }
        Ok(())
    }

    fn section_bytes(section: &StoredSection, occurrences: ArrayBytes) -> Size {
        let f = &section.canonical_facts;
        let mut r = Record::new();
        r.field("key", &section.key)?;
        r.field("variantKey", &section.variant_key)?;
        r.text(f, SECTION_TEXT, true)?;
        r.field("deliveryModality", &section.delivery_modality)?;
        r.field("synchronicity", &section.synchronicity)?;
        r.field("instructorReliability", &"NAME_ONLY")?;
        let raw = f.get("instructors");
        let names = match raw.and_then(Value::as_array) {
            Some(rows) if rows.iter().all(Value::is_object) => {
                let mut values = Vec::new();
                let mut invalid = None;
                for row in rows {
                    match row.get("name") {
                        Some(Value::String(s)) if !s.trim().is_empty() => values.push(s.trim()),
                        None | Some(Value::Null | Value::String(_)) => {
                            invalid = Some(Unknown::SparseEvidence);
                            break;
                        }
                        _ => {
                            invalid = Some(Unknown::Malformed);
                            break;
                        }
                    }
                }
                invalid.map_or_else(|| Knowledge::present(values), Knowledge::unknown)
            }
            _ => knowledge(raw, |_| None),
        };
        r.field("instructors", &names)?;
        comments(&mut r, f)?;
        let listings = f.get("crossListedSections");
        let codes: Option<BTreeSet<_>> = listings
            .and_then(Value::as_array)
            .and_then(|a| a.iter().map(code).collect());
        if let Some(unique) =
            codes.filter(|s| use_structured(f.get("crossListedSectionsText"), s.is_empty()))
        {
            r.sized(
                "crossListedSectionsText",
                known_bytes(listings, Some(joined(unique)?))?,
            );
        } else {
            r.text(
                f,
                &[("crossListedSectionsText", "crossListedSectionsText")],
                true,
            )?;
        }
        for (source, field) in [
            ("minors", "minorCodes"),
            ("honorPrograms", "honorProgramCodes"),
        ] {
            r.field(field, &array(f.get(source), code))?;
        }
        let majors = f.get("majors");
        let mut major = BTreeSet::new();
        let mut units = BTreeSet::new();
        let valid = majors.and_then(Value::as_array).is_some_and(|rows| {
            rows.iter().all(|v| {
                let Some(code) = v
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return false;
                };
                match (
                    v.get("isMajorCode").and_then(Value::as_bool),
                    v.get("isUnitCode").and_then(Value::as_bool),
                ) {
                    (Some(true), Some(false)) => {
                        major.insert(code);
                        true
                    }
                    (Some(false), Some(true)) => {
                        units.insert(code);
                        true
                    }
                    _ => false,
                }
            })
        });
        r.field("majorCodes", &knowledge(majors, |_| valid.then_some(major)))?;
        r.field("unitCodes", &knowledge(majors, |_| valid.then_some(units)))?;
        #[derive(Serialize, Ord, PartialOrd, Eq, PartialEq)]
        #[serde(rename_all = "camelCase")]
        struct UnitMajor<'a> {
            unit_code: &'a str,
            major_code: &'a str,
        }
        r.field(
            "unitMajors",
            &array(f.get("unitMajors"), |v| {
                Some(UnitMajor {
                    unit_code: v
                        .get("unitCode")?
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?,
                    major_code: v.get("majorCode")?.as_str()?.trim(),
                })
            }),
        )?;
        let mut status = Record::new();
        status.field("value", &knowledge(f.get("openStatus"), Value::as_bool))?;
        status.field("provenance", &"CATALOG_SNAPSHOT_ONLY")?;
        r.sized("catalogOpenStatus", status.0);
        let meetings = f.get("meetingTimes");
        r.sized(
            "occurrenceKeys",
            known_bytes(
                meetings,
                meetings
                    .filter(|v| v.is_array())
                    .map(|_| occurrences.bytes()),
            )?,
        );
        Ok(r.0)
    }

    fn occurrence_bytes(
        row: &StoredOccurrence,
        key: &bcsp_contracts::CatalogOccurrenceKeyV1,
    ) -> Size {
        let f = &row.canonical_facts;
        let mut r = Record::new();
        r.field("key", key)?;
        r.text(f, MEETING_TEXT, false)?;
        let mode = f.get("meetingModeCode");
        r.field(
            "modality",
            &knowledge(mode, |v| v.as_str().map(|_| &row.modality)),
        )?;
        r.field(
            "synchronicity",
            &knowledge(mode, |v| v.as_str().map(|_| &row.synchronicity)),
        )?;
        let days = knowledge(f.get("meetingDay"), |v| {
            let raw = v.as_str()?;
            if raw.trim().is_empty() {
                Some(Vec::new())
            } else {
                row.weekday.as_ref().map(|s| s.split(',').collect())
            }
        });
        r.field("days", &days)?;
        let mut time = Record::new();
        time.field("knowledge", &row.time_knowledge)?;
        if row.time_knowledge == "KNOWN" {
            time.field("startMinute", &row.start_minute)?;
            time.field("endMinute", &row.end_minute)?;
        }
        r.sized("time", time.0);
        let date = Knowledge::<&str>::unknown(Unknown::NotObserved);
        r.field("startDate", &date)?;
        r.field("endDate", &date)?;
        r.field("requiredness", &row.requiredness)?;
        r.field("kind", &row.occurrence_kind)?;
        r.field("evidence", &row.evidence)?;
        r.field("normalizationReason", &row.normalization_reason)?;
        Ok(r.0)
    }

    pub(super) fn exact(
        raw: &PublishedCatalogSnapshot,
        cancellation: Option<&PreparedRebuildCancellation>,
        reserve: &impl Fn(u64) -> Result<(), PreparedServingError>,
    ) -> Size {
        #[cfg(test)]
        EXACT_SIZING.with(|targets| targets.borrow_mut().push(raw.target.clone()));
        let rows = &raw.snapshot;
        let counts = rows.counts();
        if counts != raw.publication.counts {
            return Err(StorageError::InconsistentPublishedVersion {
                entity_kind: "Catalog counts",
            }
            .into());
        }
        let mut empty = PublishedCatalogSnapshot {
            target: raw.target.clone(),
            content_version: raw.content_version,
            publication: raw.publication.clone(),
            snapshot: Default::default(),
        };
        empty.publication.counts = Default::default();
        let mut bytes = serialized_bytes(&to_normalized_catalog_v1(&empty)?)?
            + [
                counts.course_groups,
                counts.course_variants,
                counts.sections,
                counts.occurrences,
            ]
            .into_iter()
            .map(|n| n.saturating_sub(1))
            .sum::<u64>();
        reserve(bytes)?;
        let mut charge = |n| {
            check_prepared_rebuild_cancellation(cancellation)?;
            bytes += n;
            reserve(bytes)
        };
        let mut meeting_keys = BTreeMap::<_, ArrayBytes>::new();
        for o in &rows.occurrences {
            let key = bcsp_contracts::CatalogOccurrenceKeyV1 {
                section: o.section_key.clone(),
                ordinal: o.ordinal,
            };
            meeting_keys
                .entry(&o.section_key)
                .or_default()
                .push(serialized_bytes(&key)?);
            charge(occurrence_bytes(o, &key)?)?;
        }
        let mut section_keys = BTreeMap::<_, ArrayBytes>::new();
        for s in &rows.sections {
            section_keys
                .entry(&s.variant_key)
                .or_default()
                .push(serialized_bytes(&s.key)?);
            charge(section_bytes(
                s,
                meeting_keys.remove(&s.key).unwrap_or_default(),
            )?)?;
        }
        let mut variant_keys = BTreeMap::<_, ArrayBytes>::new();
        for v in &rows.course_variants {
            variant_keys
                .entry(v.key.group())
                .or_default()
                .push(serialized_bytes(&v.key)?);
            charge(variant_bytes(
                v,
                section_keys.remove(&v.key).unwrap_or_default(),
            )?)?;
        }
        for g in &rows.course_groups {
            let mut group = Record::new();
            group.field("key", &g.key)?;
            group.sized(
                "variantKeys",
                variant_keys.remove(&g.key).unwrap_or_default().bytes(),
            );
            charge(group.0)?;
        }
        if !meeting_keys.is_empty() || !section_keys.is_empty() || !variant_keys.is_empty() {
            return Err(PreparedServingError::TargetNotPrepared(raw.target.clone()));
        }
        Ok(bytes)
    }
}

use catalog_size::exact as catalog_json_exact;

fn reserve_catalog_projection(
    budget: &BuildBudget,
    raw: &PublishedCatalogSnapshot,
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<(), PreparedServingError> {
    let reserve = |bytes| budget.catalog(&raw.target, bytes, None, 0, None);
    if reserve(catalog_json_upper(raw)?).is_err() {
        reserve(catalog_size::scalar_floor(raw)?)?;
        catalog_json_exact(raw, cancellation, &reserve)?;
    }
    Ok(())
}

// A plan entry borrows its spelling from the normalized Catalog. Ordered maps and sets
// can therefore deduplicate and select the longest label before allocating option text.
mod dictionary {
    use super::*;
    use crate::query_service::known_value;
    use std::cmp::{Ordering as Cmp, Ordering::Equal};
    use std::fmt::Write as _;
    #[derive(Clone, Copy)]
    enum Input<'a> {
        Keyword(&'a str),
        Band(u32),
        Level(&'a str),
        Instructor(&'a str),
        Location(&'a bcsp_contracts::NormalizedOccurrenceV1),
        Exam(&'a bcsp_contracts::NormalizedSectionV1),
        Subject(&'a str),
        Core(&'a str),
    }
    struct Decimal {
        buffer: [u8; 24],
        len: usize,
    }
    impl std::fmt::Write for Decimal {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.buffer[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
            self.len += s.len();
            Ok(())
        }
    }
    enum Text<'a> {
        Plain(&'a str),
        Upper(&'a str),
        Words(&'a str),
        CodeLabel(&'a str, &'a str),
        Decimal(Decimal),
    }
    #[derive(Clone, Copy)]
    enum Case {
        Display,
        Lower,
        AsciiLower,
        AsciiUpper,
    }
    impl<'a> Input<'a> {
        fn text(self, label: bool) -> Text<'a> {
            let pair = |code: Option<&'a String>, desc: Option<&'a String>| {
                let code = code.map(|v| v.trim()).filter(|v| !v.is_empty());
                let desc = desc.map(|v| v.trim()).filter(|v| !v.is_empty());
                match (code, desc, label) {
                    (Some(c), Some(d), true) => Text::CodeLabel(c, d),
                    (Some(c), _, _) => Text::Upper(c),
                    (None, Some(d), true) => Text::Plain(d),
                    (None, Some(d), false) => Text::Upper(d),
                    _ => Text::Plain(""),
                }
            };
            match self {
                Self::Keyword(s) | Self::Subject(s) | Self::Core(s) => Text::Plain(s),
                Self::Level(s) if label && s.eq_ignore_ascii_case("U") => {
                    Text::Plain("U · Undergraduate")
                }
                Self::Level(s) if label && s.eq_ignore_ascii_case("G") => {
                    Text::Plain("G · Graduate")
                }
                Self::Level(s) => Text::Upper(s),
                Self::Instructor(s) => Text::Words(s),
                Self::Location(o) => pair(known_value(&o.campus), known_value(&o.campus_name)),
                Self::Exam(s) => pair(known_value(&s.exam_code), known_value(&s.exam_code_text)),
                Self::Band(n) => {
                    let mut d = Decimal {
                        buffer: [0; 24],
                        len: 0,
                    };
                    if label {
                        write!(&mut d, "{n:03}-{:03}", n + 99)
                    } else {
                        write!(&mut d, "{n}")
                    }
                    .expect("bounded decimal label");
                    Text::Decimal(d)
                }
            }
        }
        fn dynamic_case(self) -> Case {
            match self {
                Self::Keyword(_) => Case::AsciiLower,
                Self::Subject(_) => Case::Display,
                Self::Core(_) => Case::AsciiUpper,
                _ => Case::Lower,
            }
        }
    }

    // Rust's Unicode lowercasing has one context-sensitive mapping, capital sigma.
    // Ask the standard library about one neighboring scalar at a time, so even an
    // arbitrarily long sequence of case-ignorable characters requires bounded storage.
    fn adjacent_cased(chars: impl Iterator<Item = char>) -> bool {
        for c in chars {
            if c.is_ascii_alphabetic() {
                return true;
            }
            if c.is_ascii_digit() || c.is_whitespace() {
                return false;
            }
            let mut probe = String::with_capacity(8);
            probe.push_str("AΣ");
            probe.push(c);
            if probe.to_lowercase().chars().nth(1) == Some('σ') {
                return true;
            }
            probe.push('A');
            if probe.to_lowercase().chars().nth(1) == Some('ς') {
                return false;
            }
        }
        false
    }

    impl Text<'_> {
        fn parts(&self) -> impl Iterator<Item = (&str, bool)> {
            let (head, upper, words, suffix) = match self {
                Self::Plain(v) => (*v, false, false, None),
                Self::Upper(v) => (*v, true, false, None),
                Self::Words(v) => (*v, false, true, None),
                Self::CodeLabel(c, d) => (*c, true, false, Some(*d)),
                Self::Decimal(d) => (
                    std::str::from_utf8(&d.buffer[..d.len]).unwrap(),
                    false,
                    false,
                    None,
                ),
            };
            (!words)
                .then_some((head, upper))
                .into_iter()
                .chain(
                    words
                        .then_some(head)
                        .into_iter()
                        .flat_map(str::split_whitespace)
                        .enumerate()
                        .flat_map(|(i, w)| {
                            (i != 0)
                                .then_some((" ", false))
                                .into_iter()
                                .chain(std::iter::once((w, false)))
                        }),
                )
                .chain(
                    suffix
                        .into_iter()
                        .flat_map(|s| [(" · ", false), (s, false)]),
                )
        }
        fn chars(&self, case: Case) -> impl Iterator<Item = char> {
            self.parts().flat_map(move |(s, upper)| {
                s.char_indices().flat_map(move |(i, c)| {
                    let v = if upper { c.to_ascii_uppercase() } else { c };
                    let direct = match case {
                        Case::Display => Some(v),
                        Case::AsciiLower => Some(v.to_ascii_lowercase()),
                        Case::AsciiUpper => Some(v.to_ascii_uppercase()),
                        Case::Lower if v == 'Σ' => Some(
                            if adjacent_cased(s[..i].chars().rev())
                                && !adjacent_cased(s[i + c.len_utf8()..].chars())
                            {
                                'ς'
                            } else {
                                'σ'
                            },
                        ),
                        Case::Lower => None,
                    };
                    direct.into_iter().chain(
                        direct
                            .is_none()
                            .then(|| v.to_lowercase())
                            .into_iter()
                            .flatten(),
                    )
                })
            })
        }
        fn len(&self, case: Case) -> usize {
            self.parts()
                .map(|(s, _)| {
                    if matches!(case, Case::Lower) && !s.is_ascii() {
                        s.chars()
                            .flat_map(char::to_lowercase)
                            .map(char::len_utf8)
                            .sum()
                    } else {
                        s.len()
                    }
                })
                .sum()
        }
        fn owned(&self, case: Case) -> String {
            let len = self.len(case);
            #[cfg(test)]
            DICTIONARY_TEXT_ALLOC.with(|v| v.set(v.get().max(len)));
            let mut out = String::with_capacity(len);
            if matches!(case, Case::Lower) {
                for c in self.chars(case) {
                    out.push(c);
                }
            } else {
                for (s, upper) in self.parts() {
                    let start = out.len();
                    out.push_str(s);
                    match case {
                        Case::AsciiLower => out[start..].make_ascii_lowercase(),
                        Case::AsciiUpper => out[start..].make_ascii_uppercase(),
                        Case::Display if upper => out[start..].make_ascii_uppercase(),
                        _ => {}
                    }
                }
            }
            out
        }
    }
    #[derive(Clone, Copy)]
    struct Key<'a, const DYNAMIC: bool>(Input<'a>);
    impl<const D: bool> Key<'_, D> {
        fn case(&self) -> Case {
            if D {
                self.0.dynamic_case()
            } else {
                Case::Lower
            }
        }
    }
    impl<const D: bool> Ord for Key<'_, D> {
        fn cmp(&self, other: &Self) -> Cmp {
            self.0
                .text(false)
                .chars(self.case())
                .cmp(other.0.text(false).chars(other.case()))
        }
    }
    impl<const D: bool> PartialOrd for Key<'_, D> {
        fn partial_cmp(&self, other: &Self) -> Option<Cmp> {
            Some(self.cmp(other))
        }
    }
    impl<const D: bool> PartialEq for Key<'_, D> {
        fn eq(&self, other: &Self) -> bool {
            self.cmp(other) == Equal
        }
    }
    impl<const D: bool> Eq for Key<'_, D> {}

    struct Budget<F> {
        bytes: u64,
        reserve: F,
    }
    impl<F: Fn(u64) -> Result<(), PreparedServingError>> Budget<F> {
        fn add(&mut self, n: usize) -> Result<(), PreparedServingError> {
            let next = self.bytes.saturating_add(n as u64);
            (self.reserve)(next)?;
            self.bytes = next;
            Ok(())
        }
        fn dynamic<'a>(
            &mut self,
            set: &mut BTreeSet<Key<'a, true>>,
            input: Input<'a>,
        ) -> Result<(), PreparedServingError> {
            let key = Key(input);
            if !set.contains(&key) {
                self.add(
                    size_of::<String>()
                        + 3 * size_of::<usize>()
                        + input.text(false).len(key.case()),
                )?;
                set.insert(key);
            }
            Ok(())
        }
    }
    #[cfg(test)]
    thread_local! {pub(super) static DICTIONARY_TEXT_ALLOC: std::cell::Cell<usize>=const{std::cell::Cell::new(0)};}

    fn add_option<'a, F: Fn(u64) -> Result<(), PreparedServingError>>(
        plan: &mut BTreeMap<Key<'a, false>, Input<'a>>,
        dynamic: &mut BTreeSet<Key<'a, true>>,
        budget: &mut Budget<F>,
        input: Input<'a>,
    ) -> Result<(), PreparedServingError> {
        let value_len = input.text(false).len(Case::Display);
        if value_len == 0 {
            return Ok(());
        }
        budget.dynamic(dynamic, input)?;
        let label_len = input.text(true).len(Case::Display);
        match plan.entry(Key(input)) {
            std::collections::btree_map::Entry::Vacant(e) => {
                budget.add(
                    size_of::<FilterOptionV2>() + 3 * size_of::<usize>() + value_len + label_len,
                )?;
                e.insert(input);
            }
            std::collections::btree_map::Entry::Occupied(mut e) => {
                let old = e.get().text(true).len(Case::Display);
                if label_len > old {
                    budget.add(label_len - old)?;
                    e.insert(input);
                }
            }
        }
        Ok(())
    }

    use FilterOptionsFieldV2 as OptionField;
    const FIELDS: [(OptionField, FilterFieldId); 6] = [
        (OptionField::Keyword, FilterFieldId::CourseText),
        (
            OptionField::CourseNumberBand,
            FilterFieldId::CourseNumberBand,
        ),
        (OptionField::CourseLevel, FilterFieldId::CourseLevel),
        (OptionField::Instructor, FilterFieldId::SectionInstructor),
        (
            OptionField::MeetingLocation,
            FilterFieldId::SectionMeetingLocation,
        ),
        (OptionField::ExamCode, FilterFieldId::SectionExam),
    ];
    pub(super) fn field_storage_bytes() -> usize {
        let links = 3 * size_of::<usize>();
        FIELDS.len()
            * (size_of::<(OptionField, Arc<[FilterOptionV2]>)>()
                + links
                + arc_header_bytes() as usize)
            + (FIELDS.len() + 2) * (size_of::<(FilterFieldId, BTreeSet<String>)>() + links)
    }
    pub(super) fn base_bytes() -> usize {
        size_of::<PreparedTargetDictionary>() + field_storage_bytes()
    }

    pub(super) fn build(
        catalog: &NormalizedCatalogV1,
        terms: BTreeSet<String>,
        cancel: Option<&PreparedRebuildCancellation>,
        reserve: impl Fn(u64) -> Result<(), PreparedServingError>,
    ) -> Result<(PreparedTargetDictionary, u64), PreparedServingError> {
        let mut budget = Budget { bytes: 0, reserve };
        budget.add(base_bytes())?;
        let string_node = size_of::<String>() + 3 * size_of::<usize>();
        for t in &terms {
            budget.add(string_node + t.capacity())?;
        }
        let mut identifiers = BTreeSet::new();
        for g in &catalog.course_groups {
            let id = g.key.course_string().as_str();
            if !identifiers.contains(id) {
                budget.add(string_node + id.len())?;
                identifiers.insert(id.to_owned());
            }
        }
        let mut options = BTreeMap::new();
        let mut dynamic_values = BTreeMap::new();
        for (field, filter) in FIELDS {
            let mut plan: BTreeMap<Key<'_, false>, Input<'_>> = BTreeMap::new();
            let mut dynamic = BTreeSet::new();
            let mut add = |input| {
                check_prepared_rebuild_cancellation(cancel)?;
                add_option(&mut plan, &mut dynamic, &mut budget, input)
            };
            match field {
                OptionField::Keyword => {
                    for t in terms.iter().chain(&identifiers) {
                        add(Input::Keyword(t))?;
                    }
                }
                OptionField::CourseNumberBand => {
                    for v in &catalog.course_variants {
                        if let Some(n) = known_value(&v.course_number)
                            .and_then(|s| bcsp_contracts::course_number_band(s))
                        {
                            add(Input::Band(n))?;
                        }
                    }
                }
                OptionField::CourseLevel => {
                    for v in &catalog.course_variants {
                        if let Some(s) = known_value(&v.level) {
                            add(Input::Level(s.trim()))?;
                        }
                    }
                }
                OptionField::Instructor => {
                    for s in &catalog.sections {
                        if let Some(names) = known_value(&s.instructors) {
                            for name in names {
                                add(Input::Instructor(name))?;
                            }
                        }
                    }
                }
                OptionField::MeetingLocation => {
                    for o in &catalog.occurrences {
                        add(Input::Location(o))?;
                    }
                }
                OptionField::ExamCode => {
                    for s in &catalog.sections {
                        add(Input::Exam(s))?;
                    }
                }
            }
            let mut values: Arc<[FilterOptionV2]> = plan
                .into_iter()
                .map(|(k, l)| FilterOptionV2 {
                    value: k.0.text(false).owned(Case::Display),
                    label: l.text(true).owned(Case::Display),
                })
                .collect();
            let values_mut = Arc::get_mut(&mut values).unwrap();
            if field == OptionField::CourseNumberBand {
                values_mut.sort_unstable_by_key(|o| o.value.parse::<u32>().unwrap());
            } else {
                values_mut.sort_unstable_by(|a, b| {
                    Text::Plain(&a.label)
                        .chars(Case::Lower)
                        .cmp(Text::Plain(&b.label).chars(Case::Lower))
                        .then_with(|| a.value.cmp(&b.value))
                });
            }
            options.insert(field, values);
            dynamic_values.insert(
                filter,
                dynamic
                    .into_iter()
                    .map(|k| k.0.text(false).owned(k.case()))
                    .collect(),
            );
        }
        for filter in [FilterFieldId::CourseSubject, FilterFieldId::CourseCoreCode] {
            let mut dynamic = BTreeSet::new();
            for v in &catalog.course_variants {
                check_prepared_rebuild_cancellation(cancel)?;
                if filter == FilterFieldId::CourseSubject {
                    if let Some(s) = known_value(&v.subject_code) {
                        budget.dynamic(&mut dynamic, Input::Subject(s))?;
                    }
                } else if let Some(codes) = known_value(&v.core_codes) {
                    for c in codes {
                        budget.dynamic(&mut dynamic, Input::Core(c))?;
                    }
                }
            }
            dynamic_values.insert(
                filter,
                dynamic
                    .into_iter()
                    .map(|k| k.0.text(false).owned(k.case()))
                    .collect(),
            );
        }
        Ok((
            PreparedTargetDictionary {
                options,
                dynamic_values,
                keyword_fts_values: terms,
                keyword_identifier_values: identifiers,
            },
            budget.bytes,
        ))
    }
}

// Prepared query indexes use one map bucket per distinct key hash. A collision replaces
// several buckets with one bucket and its ordinal vector, which fits within this estimate.
fn index_bucket_bytes() -> usize {
    size_of::<u64>() + size_of::<Result<usize, Vec<usize>>>() + 3 * size_of::<usize>()
}
#[derive(Clone, Copy)]
enum IndexSize {
    Lower,
    Upper,
    Exact,
}
fn bucket_reservation<'a, K: std::hash::Hash + 'a>(
    keys: impl ExactSizeIterator<Item = &'a K>,
    mode: IndexSize,
) -> usize {
    use std::hash::{DefaultHasher, Hash, Hasher};
    match mode {
        IndexSize::Lower => keys.len() * size_of::<usize>(),
        IndexSize::Upper => keys.len() * index_bucket_bytes(),
        IndexSize::Exact => {
            let mut hashes: Vec<_> = keys
                .map(|key| {
                    let mut h = DefaultHasher::new();
                    Hash::hash(key, &mut h);
                    h.finish()
                })
                .collect();
            hashes.sort_unstable();
            hashes
                .chunk_by(|a, b| a == b)
                .map(|bucket| {
                    index_bucket_bytes()
                        + if bucket.len() > 1 {
                            bucket.len().next_power_of_two() * size_of::<usize>()
                        } else {
                            0
                        }
                })
                .sum()
        }
    }
}
fn reserve_index(
    mut estimate: impl FnMut(IndexSize) -> Result<(), PreparedServingError>,
) -> Result<(), PreparedServingError> {
    if estimate(IndexSize::Upper).is_ok() {
        return Ok(());
    }
    // The lower bound also covers the temporary sorted hash vector. Only size collision
    // buckets individually when their smaller representation can change admission.
    estimate(IndexSize::Lower)?;
    estimate(IndexSize::Exact)
}
fn corpus_reservation(
    term: &TermId,
    catalogs: &BTreeMap<TermCampusKey, PreparedTargetCatalog>,
    mode: IndexSize,
) -> u64 {
    let mut n = size_of::<PreparedCatalogCorpus>() + term.as_str().len();
    for (key, entry) in catalogs {
        let c = &entry.catalog;
        let buckets = bucket_reservation(c.course_groups.iter().map(|x| &x.key), mode)
            + bucket_reservation(c.course_variants.iter().map(|x| &x.key), mode)
            + bucket_reservation(c.sections.iter().map(|x| &x.key), mode)
            + bucket_reservation(c.occurrences.iter().map(|x| &x.key), mode);
        let target_index = size_of::<usize>()
            + 2 * size_of::<Vec<usize>>()
            + 4 * size_of::<BTreeMap<u64, usize>>();
        n += size_of::<Arc<NormalizedCatalogV1>>()
            + 2 * key_bytes(key) as usize
            + size_of::<CatalogContentVersion>()
            + target_index
            + (c.course_groups.len() + c.sections.len()) * size_of::<usize>()
            + buckets;
    }
    n as u64
}
fn overlay_reservation(catalog: &NormalizedCatalogV1, mode: IndexSize) -> u64 {
    let n = catalog.sections.len();
    let capacity = if n == 0 {
        0
    } else {
        n.next_power_of_two().max(4)
    };
    (size_of::<PreparedQueryOpenOverlay>()
        + catalog.target.term().as_str().len()
        + catalog.target.campus().as_str().len()
        + capacity * size_of::<OpenEvidence>()
        + bucket_reservation(catalog.sections.iter().map(|x| &x.key), mode)
        + catalog
            .sections
            .iter()
            .map(|s| {
                s.key.term().as_str().len()
                    + s.key.campus().as_str().len()
                    + s.key.index().as_str().len()
            })
            .sum::<usize>()) as u64
}

#[cfg(test)]
thread_local! {static EXACT_SIZING:std::cell::RefCell<Vec<TermCampusKey>>=const{std::cell::RefCell::new(Vec::new())};static PROJECTED_OVERLAYS:std::cell::Cell<u64>=const{std::cell::Cell::new(0)};static NORMALIZED_TARGETS:std::cell::RefCell<Vec<TermCampusKey>>=const{std::cell::RefCell::new(Vec::new())};}

enum BuildTargets<'a> {
    Term(&'a [TermCampusKey]),
    Probe(&'a TermCampusKey),
}
impl BuildTargets<'_> {
    fn keys(&self) -> &[TermCampusKey] {
        match self {
            Self::Term(keys) => keys,
            Self::Probe(key) => std::slice::from_ref(key),
        }
    }
}

impl<C: ApplicationClock, P: RefreshPolicyProvider> LocalBuilder<'_, C, P> {
    fn plan_republications(
        &self,
        storage: &OperationalStorage,
        local: &PreparedLocalSnapshot,
        base: Option<&PreparedLocalSnapshot>,
        keys: &[TermCampusKey],
    ) -> Result<(), PreparedServingError> {
        let Some((old, resident)) = base.and_then(|s| Some((s, s.resident.as_ref()?))) else {
            return Ok(());
        };
        let directory = local.without_term()?;
        let mut budget = BuildBudget::new(&self.registry.allocations, &directory, base);
        for key in keys {
            if !local.window.is_ready(key) {
                continue;
            }
            if let Some(entry) = resident.foundation.catalogs.get(key)
                && let Some(g) = local.window.source.targets.get(key)
                && old
                    .window
                    .source
                    .targets
                    .get(key)
                    .is_some_and(|o| o.same_content(g) && o.last_published != g.last_published)
            {
                match foundation_generation(storage, key)
                    .and_then(|source| entry.publication_update(&source))
                {
                    Ok(Some((_, bytes))) => {
                        budget.charge(|_| bytes.saturating_mul(4) + arc_header_bytes())?
                    }
                    Ok(None) => {}
                    Err(error) if self.isolate && error.is_source_integrity_failure() => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    // Use the published directory for a probe when its source evidence still matches.
    // No second copy of the directory is needed while the target owns heavy allocations.
    fn recovery_probe(
        &self,
        storage: &mut OperationalStorage,
        local: &PreparedLocalSnapshot,
        base: Option<&PreparedLocalSnapshot>,
        key: &TermCampusKey,
        proof: &mut ComponentVerification,
    ) -> Result<Option<PreparedLocalSnapshot>, PreparedServingError> {
        let dirty = self.registry.dirty_state()?;
        let stamp = CapacityStamp::capture(&dirty, local, key.term());
        let cached = dirty.check_capacity(local, key.term());
        let prior_probe = if cached.is_err() {
            dirty.capacity.get(key.term()).and_then(|r| r.probe.clone())
        } else {
            None
        };
        let leased = dirty.lease.strong_count() > 0;
        drop(dirty);
        if leased {
            proof.deferred_probes.insert(key.clone());
            return Ok(None);
        }
        let mut verified = ComponentVerification::default();
        let result = cached.and_then(|()| {
            let lease = Arc::new(TermLease(self.registry.allocations.clone()));
            self.build_term(
                storage,
                local.without_term()?,
                base,
                BuildTargets::Probe(key),
                lease,
                &mut verified,
            )
        });
        match result {
            Ok(snapshot) => {
                proof.catalogs.append(&mut verified.catalogs);
                proof.overlays.append(&mut verified.overlays);
                Ok(Some(snapshot))
            }
            Err(PreparedServingError::ResidentBudgetExceeded {
                estimated_bytes, ..
            }) => {
                if prior_probe.is_none() {
                    proof.new_probe_rejections.insert(key.term().clone());
                }
                proof.probe_capacity.insert(
                    key.term().clone(),
                    prior_probe.unwrap_or(ProbeCapacity {
                        stamp,
                        bytes: estimated_bytes,
                        directory_bytes: local.without_term()?.resident_estimated_bytes,
                    }),
                );
                proof.deferred_probes.insert(key.clone());
                Ok(None)
            }
            Err(PreparedServingError::LiveGenerationOverlap) => {
                proof.deferred_probes.insert(key.clone());
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn probe_masked(
        &self,
        storage: &mut OperationalStorage,
        base: &PreparedLocalSnapshot,
        keys: &BTreeSet<TermCampusKey>,
        proof: &mut ComponentVerification,
    ) -> Result<
        BTreeMap<TermCampusKey, window_summary::HeavyFailureSourceStamp>,
        PreparedServingError,
    > {
        let mut checked = BTreeMap::new();
        if base.resident.is_some() || base.fts.is_none() || base.window.fts_failed {
            return Ok(checked);
        }
        for key in keys {
            if base.window.fts_failed_targets.contains(key)
                || !base.window.heavy_failures.contains_key(key)
            {
                continue;
            }
            let eligible = storage.with_catalog_read(|read| {
                let state = read.state(key)?;
                if !state.complete.ready
                    || base.window.source.targets.get(key)
                        != Some(&PreparedWindowIndex::generation(&state))
                {
                    return Ok(false);
                }
                read.verify_publication(key, &state)?;
                Ok::<_, PreparedServingError>(true)
            });
            match eligible {
                Ok(false) => continue,
                Err(e) if self.isolate && e.is_source_integrity_failure() => continue,
                Err(e) => return Err(e),
                Ok(true) => {}
            }
            match WindowOpenState::read(storage, key) {
                Ok(state) if base.window.open.get(key) == Some(&state) => {}
                Err(error) if !self.isolate || !error.is_source_integrity_failure() => {
                    return Err(error);
                }
                _ => continue,
            }
            let probe = self.recovery_probe(storage, base, Some(base), key, proof)?;
            let failure = probe
                .as_ref()
                .and_then(|p| p.window.heavy_failures.get(key))
                .or_else(|| base.window.heavy_failures.get(key));
            checked.insert(key.clone(), failure.cloned().unwrap_or_default());
        }
        Ok(checked)
    }

    fn build_term(
        &self,
        storage: &mut OperationalStorage,
        mut local: PreparedLocalSnapshot,
        previous: Option<&PreparedLocalSnapshot>,
        scope: BuildTargets<'_>,
        lease: Arc<TermLease>,
        proof: &mut ComponentVerification,
    ) -> Result<PreparedLocalSnapshot, PreparedServingError> {
        let keys = scope.keys();
        let term = keys
            .first()
            .ok_or(PreparedServingError::SnapshotUnavailable)?
            .term();
        let base = previous.and_then(|s| s.resident.as_ref());
        if base.is_some_and(|r| &r.term != term || !Arc::ptr_eq(&r.lease, &lease)) {
            return Err(PreparedServingError::TermDrainRequired);
        }
        let policy = self.runtime.refresh_policy()?;
        let fts = local
            .fts
            .as_ref()
            .ok_or(PreparedServingError::PreparedFtsUnavailable)?;
        let directory = local.without_term()?;
        let reclaim_wrapper = if let Some(base) = previous
            .filter(|s| matches!(scope, BuildTargets::Term(_)) && !s.can_reduce_overlap(&directory))
        {
            let dirty = self.registry.dirty_state()?;
            let slot = self
                .registry
                .current
                .read()
                .map_err(|_| PreparedServingError::RegistryUnavailable)?;
            slot.as_ref().is_some_and(|s| {
                s.local().is_some_and(|v| std::ptr::eq(v, base))
                    && !self.registry.allocations.externally_pinned(s, &dirty, 2)
            }) && self.registry.allocations.older(Some(base)).is_empty()
        } else {
            false
        };
        let mut budget =
            BuildBudget::for_term(self.registry, &directory, previous, reclaim_wrapper);
        let containers = size_of::<PreparedTermFoundation>() as u64
            + arc_header_bytes()
            + size_of::<BTreeMap<TermCampusKey, PreparedOpenOverlay>>() as u64
            + term.as_str().len() as u64;
        budget.charge(|_| containers)?;
        let mut catalogs = BTreeMap::new();
        let mut catalog_failures = BTreeSet::new();
        let mut open_failures = BTreeSet::new();
        let mut states = BTreeMap::new();
        for key in keys {
            check_prepared_rebuild_cancellation(self.cancellation)?;
            let generation = storage.with_catalog_read(|r| {
                let state = r.state(key)?;
                Ok::<_, PreparedServingError>(FoundationTargetGeneration {
                    catalog: PreparedWindowIndex::generation(&state),
                    publication: state.catalog.and_then(|c| c.last_published),
                    open_catalog_content_version: state.complete.open_catalog_content_version,
                    open_lkg_attempt: state.complete.open_lkg_attempt_id,
                })
            });
            let Some(generation) =
                local_target_result(generation, key, self.isolate, &mut catalog_failures)?
            else {
                continue;
            };
            if Some(&generation.catalog) != local.window.source.targets.get(key) {
                if local.window.unavailable_targets.contains(key) {
                    continue;
                }
                return Err(PreparedServingError::PublicationChanged);
            }
            let Some(open) = local_target_result(
                WindowOpenState::read(storage, key),
                key,
                self.isolate,
                &mut open_failures,
            )?
            else {
                continue;
            };
            states.insert(key.clone(), open);
            if !(local.window.is_ready(key)
                || (matches!(scope, BuildTargets::Probe(_))
                    && generation.catalog.ready
                    && local.window.heavy_failures.contains_key(key)
                    && !local.window.fts_failed_targets.contains(key)))
            {
                continue;
            }
            let entry = (|| {
                if fts.healthy()
                    && !local
                        .ranking
                        .targets
                        .get(key)
                        .is_some_and(|g| g.same_catalog_source(&generation.catalog))
                {
                    return Err(PreparedServingError::PublicationChanged);
                }
                let old = base
                    .and_then(|r| r.foundation.catalogs.get(key))
                    .filter(|_| {
                        previous.is_some_and(|s| {
                            s.window
                                .source
                                .targets
                                .get(key)
                                .is_some_and(|g| g.same_content(&generation.catalog))
                        })
                    });
                let (catalog, bytes) = if let Some(entry) = old {
                    match entry.publication_update(&generation)? {
                        None => (entry.catalog.clone(), entry.catalog_json_bytes),
                        Some((provenance, bytes)) => {
                            budget.catalog(
                                key,
                                bytes,
                                None,
                                entry.dictionary_estimated_bytes,
                                Some(&entry.dictionary),
                            )?;
                            let mut catalog = entry.catalog.as_ref().clone();
                            catalog.provenance = provenance;
                            (Arc::new(catalog), bytes)
                        }
                    }
                } else {
                    let raw = load_prepared_catalog(storage, key)?;
                    reserve_catalog_projection(&budget, &raw, self.cancellation)?;
                    #[cfg(test)]
                    NORMALIZED_TARGETS.with(|list| list.borrow_mut().push(key.clone()));
                    let catalog = Arc::new(to_normalized_catalog_v1(&raw)?);
                    drop(raw);
                    let bytes = serialized_bytes(catalog.as_ref())?;
                    (catalog, bytes)
                };
                if let Some(entry) = old
                    && previous.is_some_and(|old| {
                        old.window.fts_failed == local.window.fts_failed
                            && old.ranking.partition(key) == local.ranking.partition(key)
                    })
                {
                    return Ok(PreparedTargetCatalog {
                        catalog,
                        catalog_json_bytes: bytes,
                        ..entry.clone()
                    });
                }
                budget.catalog(
                    key,
                    bytes,
                    Some(&catalog),
                    dictionary::base_bytes() as u64,
                    None,
                )?;
                let terms = if fts.healthy() {
                    // Bound the vocabulary before collecting owned terms from the sealed index.
                    let (count, text) = fts.term_set_size(key, catalog.content_version.get())?;
                    let minimum = count
                        .saturating_mul((size_of::<String>() + 3 * size_of::<usize>()) as u64)
                        .saturating_add(text);
                    budget.catalog(
                        key,
                        bytes,
                        Some(&catalog),
                        minimum + dictionary::base_bytes() as u64,
                        None,
                    )?;
                    fts.term_set(key, catalog.content_version.get())?
                } else {
                    BTreeSet::new()
                };
                let (dictionary, dictionary_estimated_bytes) =
                    dictionary::build(&catalog, terms, self.cancellation, |dict| {
                        budget.catalog(key, bytes, Some(&catalog), dict, None)
                    })?;
                Ok(PreparedTargetCatalog {
                    catalog,
                    catalog_json_bytes: bytes,
                    dictionary: Arc::new(dictionary),
                    dictionary_estimated_bytes,
                })
            })();
            if let Some(entry) =
                local_target_result(entry, key, self.isolate, &mut catalog_failures)?
            {
                budget.add_entry(key, &entry)?;
                catalogs.insert(key.clone(), entry);
            }
        }
        let build_corpus =
            |catalogs: &BTreeMap<TermCampusKey, PreparedTargetCatalog>,
             budget: &BuildBudget|
             -> Result<Option<Arc<PreparedCatalogCorpus>>, PreparedServingError> {
                if catalogs.is_empty() {
                    return Ok(None);
                }
                if let Some(base) = base
                    && base.foundation.catalogs.len() == catalogs.len()
                    && catalogs.iter().all(|(k, e)| {
                        base.foundation
                            .catalogs
                            .get(k)
                            .is_some_and(|old| Arc::ptr_eq(&old.catalog, &e.catalog))
                    })
                {
                    return Ok(base.foundation.corpus.clone());
                }
                reserve_index(|mode| {
                    let bytes = corpus_reservation(term, catalogs, mode) + arc_header_bytes();
                    budget.reserve(|_| bytes)
                })?;
                let mut inputs = Vec::with_capacity(catalogs.len());
                inputs.extend(catalogs.values().map(|e| e.catalog.clone()));
                PreparedCatalogCorpus::try_new_with_cancellation(inputs, || {
                    self.cancellation
                        .is_some_and(PreparedRebuildCancellation::requested)
                })
                .map(|c| Some(Arc::new(c)))
                .map_err(|e| {
                    if e == CorpusError::Cancelled {
                        PreparedServingError::RebuildCancelled
                    } else {
                        e.into()
                    }
                })
            };
        let rebuild_budget = |catalogs: &BTreeMap<TermCampusKey, PreparedTargetCatalog>,
                              open: &BTreeMap<TermCampusKey, PreparedOpenOverlay>|
         -> Result<BuildBudget, PreparedServingError> {
            let mut budget =
                BuildBudget::for_term(self.registry, &directory, previous, reclaim_wrapper);
            budget.charge(|_| containers)?;
            for (k, e) in catalogs {
                budget.add_entry(k, e)?;
            }
            for (k, o) in open {
                budget.add_overlay(k, o)?;
            }
            Ok(budget)
        };
        let mut open = BTreeMap::new();
        let mut corpus = match build_corpus(&catalogs, &budget) {
            Err(error @ PreparedServingError::Corpus(_)) if self.isolate => {
                let count = catalogs.len();
                catalogs.retain(|k, e| {
                    if bcsp_query::CatalogCorpus::try_new(std::slice::from_ref(e.catalog.as_ref()))
                        .is_ok()
                    {
                        true
                    } else {
                        catalog_failures.insert(k.clone());
                        false
                    }
                });
                if count == catalogs.len() {
                    return Err(error);
                }
                budget = rebuild_budget(&catalogs, &open)?;
                build_corpus(&catalogs, &budget)?
            }
            result => result?,
        };
        if let Some(c) = &corpus {
            budget.charge(|s| {
                if s.corpora.contains(&Arc::as_ptr(c)) {
                    0
                } else {
                    c.index_estimated_bytes() + arc_header_bytes()
                }
            })?;
        }
        proof.catalogs.extend(catalogs.keys().cloned());
        for (key, entry) in &catalogs {
            check_prepared_rebuild_cancellation(self.cancellation)?;
            let old = base.and_then(|r| r.open.get(key)).filter(|o| {
                previous.is_some_and(|s| {
                    s.window
                        .source
                        .targets
                        .get(key)
                        .zip(local.window.source.targets.get(key))
                        .is_some_and(|(a, b)| a.same_content(b))
                }) && states[key].active_stamp()
                    == Some((
                        o.catalog_content_version,
                        o.observation_sequence,
                        o.attempt_sequence,
                        o.last_failure_attempt_sequence,
                    ))
            });
            let projected = if let Some(old) = old {
                Ok(old.clone())
            } else {
                reserve_index(|mode| {
                    budget.overlay(key, overlay_reservation(&entry.catalog, mode), None)
                })?;
                project_prepared_open_overlay(
                    storage,
                    self.runtime,
                    self.open_runtime,
                    policy,
                    key,
                    &entry.catalog,
                    corpus.as_deref().expect("resident corpus"),
                )
            };
            if let Some(o) = local_target_result(projected, key, self.isolate, &mut open_failures)?
            {
                let observed = WindowOpenState::read(storage, key)?;
                if observed.active_stamp()
                    != Some((
                        o.catalog_content_version,
                        o.observation_sequence,
                        o.attempt_sequence,
                        o.last_failure_attempt_sequence,
                    ))
                    || local.window.source.targets.get(key)
                        != Some(&foundation_generation(storage, key)?.catalog)
                {
                    return Err(PreparedServingError::PublicationChanged);
                }
                states.insert(key.clone(), observed);
                budget.add_overlay(key, &o)?;
                open.insert(key.clone(), o);
                proof.overlays.insert(key.clone());
            }
        }
        if open.len() != catalogs.len() {
            catalogs.retain(|k, _| open.contains_key(k));
            drop(corpus);
            budget = rebuild_budget(&catalogs, &open)?;
            corpus = build_corpus(&catalogs, &budget)?;
        }
        states.retain(|k, v| local.window.open.get(k) != Some(v));
        if !states.is_empty() || !catalog_failures.is_empty() || !open_failures.is_empty() {
            let w = Arc::make_mut(&mut local.window);
            w.open.extend(states);
            for k in &catalog_failures {
                w.record_heavy_failure(k, HeavyComponent::Catalog);
            }
            for k in &open_failures {
                w.record_heavy_failure(k, HeavyComponent::Open);
            }
            w.finish()?;
        }
        let bytes = catalogs
            .iter()
            .fold(
                size_of::<PreparedTermFoundation>() as u64 + arc_header_bytes(),
                |sum, (k, e)| {
                    sum.saturating_add(BuildBudget::entry_bytes(k))
                        .saturating_add(e.catalog_json_bytes.saturating_mul(4))
                        .saturating_add(e.dictionary_estimated_bytes + 2 * arc_header_bytes())
                },
            )
            .saturating_add(
                corpus
                    .as_ref()
                    .map_or(0, |c| c.index_estimated_bytes() + arc_header_bytes()),
            );
        let resident = PreparedResidentTerm {
            term: term.clone(),
            foundation: Arc::new(PreparedTermFoundation {
                catalogs,
                corpus,
                bytes,
            }),
            open,
            lease,
        };
        PreparedLocalSnapshot::from_parts(local.window, local.fts, local.ranking, Some(resident))
    }
}

impl PreparedLocalSnapshot {
    pub(super) fn replace_overlays<C: ApplicationClock, P: RefreshPolicyProvider>(
        &self,
        storage: &mut OperationalStorage,
        runtime: &SharedRuntimeContext<C, P>,
        open_runtime: &OpenRuntimeSnapshotRegistry,
        targets: &[TermCampusKey],
        base: &Self,
    ) -> Result<Self, PreparedServingError> {
        let policy = runtime.refresh_policy()?;
        let mut resident = self
            .resident
            .clone()
            .ok_or(PreparedServingError::SnapshotUnavailable)?;
        let mut window = self.window.clone();
        let targets: BTreeSet<_> = targets.iter().collect();
        for key in &targets {
            let state = WindowOpenState::read(storage, key)?;
            if window.open.get(*key) != Some(&state) {
                Arc::make_mut(&mut window)
                    .open
                    .insert((*key).clone(), state);
            }
            resident.open.remove(*key);
        }
        if !Arc::ptr_eq(&window, &self.window) {
            Arc::make_mut(&mut window).finish()?;
        }
        let partial = Self::from_parts(
            window.clone(),
            self.fts.clone(),
            self.ranking.clone(),
            Some(resident.clone()),
        )?;
        let mut budget = BuildBudget::new(self.allocations()?, &partial, Some(base));
        for target in targets {
            let entry = resident
                .foundation
                .catalogs
                .get(target)
                .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))?;
            if window.source.targets.get(target)
                != Some(&foundation_generation(storage, target)?.catalog)
            {
                return Err(PreparedServingError::PublicationChanged);
            }
            // A replacement contains the same ordered set of section keys. Evidence states do
            // not affect the byte count of their fixed-size records or the section-key index.
            if let Some(old) = self.resident.as_ref().and_then(|r| r.open.get(target)) {
                budget.overlay(target, old.execution_bytes, None)?;
            } else {
                reserve_index(|mode| {
                    budget.overlay(target, overlay_reservation(&entry.catalog, mode), None)
                })?;
            }
            #[cfg(test)]
            PROJECTED_OVERLAYS.with(|n| n.set(n.get() + 1));
            let overlay = project_prepared_open_overlay(
                storage,
                runtime,
                open_runtime,
                policy,
                target,
                &entry.catalog,
                resident
                    .foundation
                    .corpus
                    .as_deref()
                    .expect("resident target corpus"),
            )?;
            let state = WindowOpenState::read(storage, target)?;
            if state.active_stamp()
                != Some((
                    overlay.catalog_content_version,
                    overlay.observation_sequence,
                    overlay.attempt_sequence,
                    overlay.last_failure_attempt_sequence,
                ))
                || window.open.get(target) != Some(&state)
            {
                return Err(PreparedServingError::PublicationChanged);
            }
            budget.add_overlay(target, &overlay)?;
            resident.open.insert(target.clone(), overlay);
        }
        let local = Self::from_parts(
            window,
            self.fts.clone(),
            self.ranking.clone(),
            Some(resident),
        )?;
        let mut pair = LiveLocalBytes::default();
        pair.add(&local);
        pair.add(base);
        if pair.bytes > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
            if base.can_reduce_overlap(&local) {
                return Err(PreparedServingError::TermDrainRequired);
            }
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        Ok(local)
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct LocalInstall<'a> {
    pub admission: Option<(&'a [TermCampusKey], PreparedRead)>,
    pub stage_expected: Option<u64>,
    pub repair_term: Option<&'a TermId>,
    pub revision: Option<&'a TermRevision>,
    pub open_revision: Option<&'a OpenRevision>,
    pub observed_catalog: Option<&'a OpenRevision>,
    pub fts_health: Option<u64>,
    pub ranking: Option<u64>,
    pub recoveries: Option<&'a BTreeSet<u64>>,
    pub proof: Option<&'a ComponentVerification>,
    pub defer_term: Option<&'a TermId>,
    pub finish_resume: bool,
    pub verified_directory: bool,
    pub needs_restore: bool,
    pub open_epochs: Option<&'a BTreeMap<TermCampusKey, BTreeSet<u64>>>,
    pub built: bool,
    pub retry_overlap: bool,
    pub rejection: Option<(&'a TermId, u64)>,
}

pub(super) fn retire_open_epochs(
    dirty: &mut PreparedDirtyState,
    completed: &BTreeMap<TermCampusKey, BTreeSet<u64>>,
    deferred: Option<&TermId>,
) {
    for (key, ids) in completed {
        if deferred == Some(key.term()) {
            continue;
        }
        if let Some(active) = dirty.open_epochs.get_mut(key) {
            active.retain(|id, phase| !ids.contains(id) || !phase.committed());
            if active.is_empty() {
                dirty.open_epochs.remove(key);
                dirty.refresh_open_metadata.remove(key);
            }
        }
    }
}

pub(super) struct TermFlight {
    id: u64,
    term: TermId,
    waiters: usize,
    phase: FlightPhase,
}

enum FlightPhase {
    Queued,
    Building,
    Finished(Result<(), Arc<PreparedServingError>>),
}

// Revalidate the requested term when another publication changes its window allocation.
struct RequestedScope<'a> {
    repairing: bool,
    repair_targets: BTreeSet<TermCampusKey>,
    window: Weak<PreparedWindowIndex>,
    coverage: Vec<(TermCampusKey, bool, bool)>,
    term: &'a TermId,
    targets: &'a [TermCampusKey],
    read: PreparedRead,
}

impl<'a> RequestedScope<'a> {
    fn coverage(window: &PreparedWindowIndex, term: &TermId) -> Vec<(TermCampusKey, bool, bool)> {
        product_target_keys(term)
            .into_iter()
            .map(|key| {
                let selected = window.discovery.targets.iter().any(|t| t.key == key);
                let ready = window.is_ready(&key);
                (key, selected, ready)
            })
            .collect()
    }
    fn matches(&self, window: &Arc<PreparedWindowIndex>) -> bool {
        Weak::ptr_eq(&self.window, &Arc::downgrade(window))
            || self.coverage == Self::coverage(window, self.term)
    }
    fn claimed_scope_matches(&self, window: &Arc<PreparedWindowIndex>) -> bool {
        if self.matches(window) {
            return true;
        }
        self.repairing
            && self
                .coverage
                .iter()
                .zip(Self::coverage(window, self.term))
                .all(
                    |((key, selected, ready), (next, now_selected, now_ready))| {
                        key == &next
                            && ((*selected == now_selected && *ready == now_ready)
                                || (!ready && now_ready && self.repair_targets.contains(key)))
                    },
                )
    }
}

struct FlightWaiter<'a> {
    registry: &'a PreparedServingRegistry,
    id: u64,
    leading: bool,
}

impl Drop for FlightWaiter<'_> {
    fn drop(&mut self) {
        if let Ok(mut dirty) = self.registry.dirty.lock()
            && let Some(pos) = dirty.flights.iter().position(|f| f.id == self.id)
        {
            let flight = &mut dirty.flights[pos];
            flight.waiters -= 1;
            if flight.waiters == 0 {
                dirty.flights.remove(pos);
            } else if self.leading {
                flight.phase =
                    FlightPhase::Finished(Err(Arc::new(PreparedServingError::SnapshotRebuilding)));
            }
            self.registry.notify_admission_changed(&dirty);
        }
    }
}

impl PreparedServingRegistry {
    pub(crate) fn query_recovery_needed(
        &self,
        snapshot: &PreparedServingSnapshot,
        keys: &[TermCampusKey],
        read: PreparedRead,
    ) -> Result<bool, PreparedServingError> {
        let dirty = self.dirty_state()?;
        Ok(!self.closed.load(Ordering::Acquire)
            && dirty.query_recovery_needed(snapshot, keys, read))
    }

    pub(crate) fn resume_query_directory<
        S: crate::ProductStorageAccess,
        C: ApplicationClock,
        P: RefreshPolicyProvider,
    >(
        &self,
        access: &S,
        runtime: &SharedRuntimeContext<C, P>,
        open_runtime: &OpenRuntimeSnapshotRegistry,
        keys: &[TermCampusKey],
        read: PreparedRead,
    ) -> Result<(), PreparedServingError> {
        if !self.directory_repair_pending.load(Ordering::Acquire) {
            return Ok(());
        }
        let pending = {
            let dirty = self.dirty_state()?;
            dirty.worker.is_none()
                && (dirty.directory_closed
                    || self
                        .current
                        .read()
                        .map_err(|_| PreparedServingError::RegistryUnavailable)?
                        .as_ref()
                        .and_then(|s| s.local())
                        .is_some_and(|s| s.window.rebuilding_discovery))
        };
        let idle = pending && self.allocations.try_writer().map(drop).is_ok();
        if idle {
            match self.refresh_query_directory(access, runtime, open_runtime, keys, read) {
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
                    if matches!(read, PreparedRead::Catalog | PreparedRead::Directory)
                        && !self.dirty_state()?.directory_closed =>
                {
                    Ok(())
                }
                result => result,
            }
        } else {
            Ok(())
        }
    }

    pub(crate) fn refresh_query_directory<
        S: crate::ProductStorageAccess,
        C: ApplicationClock,
        P: RefreshPolicyProvider,
    >(
        &self,
        access: &S,
        runtime: &SharedRuntimeContext<C, P>,
        open_runtime: &OpenRuntimeSnapshotRegistry,
        keys: &[TermCampusKey],
        read: PreparedRead,
    ) -> Result<(), PreparedServingError> {
        LocalBuilder {
            registry: self,
            runtime,
            open_runtime,
            cancellation: None,
            isolate: true,
        }
        .refresh(access, LocalRefresh::QueryDirectory(keys, read), None)
        .map(|_| ())
    }

    fn expected_publication(
        &self,
        expected: &Arc<PreparedServingSnapshot>,
    ) -> Result<u64, PreparedServingError> {
        let dirty = self.dirty_state()?;
        let slot = self
            .current
            .read()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        if slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, expected)) {
            Ok(dirty.publication_id)
        } else {
            Err(PreparedServingError::SupersededBuild)
        }
    }

    fn wait_for_space(
        &self,
        observed_releases: u64,
        remaining: &mut Duration,
        retried_unpinned: &mut bool,
        cancellation: Option<&PreparedRebuildCancellation>,
    ) -> Result<(), PreparedServingError> {
        if self.allocations.releases.load(Ordering::Acquire) != observed_releases {
            return Ok(());
        }
        let pins = || -> Result<_, PreparedServingError> {
            let dirty = self.dirty_state()?;
            let slot = self
                .current
                .read()
                .map_err(|_| PreparedServingError::RegistryUnavailable)?;
            let pinned = match slot.as_ref() {
                Some(base) => self.allocations.externally_pinned(base, &dirty, 1),
                None if dirty.directory_closed => false,
                None => return Err(PreparedServingError::SnapshotUnavailable),
            };
            Ok((dirty.publication_id, pinned))
        };
        let (generation, pinned) = pins()?;
        let older = {
            let slot = self
                .current
                .read()
                .map_err(|_| PreparedServingError::RegistryUnavailable)?;
            self.allocations
                .older(slot.as_ref().and_then(|s| s.local()))
        };
        if older.is_empty() && !pinned {
            if std::mem::replace(retried_unpinned, true) {
                return Err(PreparedServingError::SnapshotRebuilding);
            }
            return Ok(());
        }
        *retried_unpinned = false;
        let start = Instant::now();
        while self.allocations.releases.load(Ordering::Acquire) == observed_releases
            && older.iter().all(|w| w.strong_count() > 0)
            && (!pinned || pins()? == (generation, true))
        {
            check_prepared_rebuild_cancellation(cancellation)?;
            if start.elapsed() >= *remaining || self.closed.load(Ordering::Acquire) {
                return Err(PreparedServingError::SnapshotRebuilding);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        *remaining = remaining.saturating_sub(start.elapsed());
        Ok(())
    }
    fn publish_candidate(
        &self,
        expected: Option<Arc<PreparedServingSnapshot>>,
        local: PreparedLocalSnapshot,
        revision: Option<u64>,
        worker: Option<WorkerBuild<'_>>,
        controls: LocalInstall<'_>,
    ) -> Result<RefreshStep, PreparedServingError> {
        let Some(resident) = &local.resident else {
            return self
                .stage_directory(expected, local, revision, worker, controls)
                .map(RefreshStep::Published);
        };
        let term = resident.term.clone();
        let can_stage = expected
            .as_deref()
            .and_then(PreparedServingSnapshot::local)
            .is_some_and(|old| old.can_reduce_overlap(&local));
        let directory = local.without_term()?;
        let identity = expected
            .as_ref()
            .map(|s| self.expected_publication(s))
            .transpose()?;
        drop(expected);
        let controls = LocalInstall {
            stage_expected: identity,
            ..controls
        };
        match self.install_snapshot(None, local, revision, worker, controls) {
            Err(PreparedServingError::TermDrainRequired) if can_stage => {
                self.stage_directory(
                    None,
                    directory,
                    revision,
                    worker,
                    LocalInstall {
                        built: false,
                        rejection: None,
                        defer_term: Some(&term),
                        needs_restore: true,
                        ..controls
                    },
                )?;
                Ok(RefreshStep::Resume)
            }
            result => result.map(RefreshStep::Published),
        }
    }

    fn stage_directory(
        &self,
        expected: Option<Arc<PreparedServingSnapshot>>,
        directory: PreparedLocalSnapshot,
        revision: Option<u64>,
        worker: Option<WorkerBuild<'_>>,
        controls: LocalInstall<'_>,
    ) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError> {
        debug_assert!(directory.resident.is_none());
        let identity = expected
            .as_ref()
            .map(|s| self.expected_publication(s))
            .transpose()?;
        drop(expected);
        self.install_snapshot(
            None,
            directory,
            revision,
            worker,
            LocalInstall {
                stage_expected: identity.or(controls.stage_expected),
                ..controls
            },
        )
    }

    fn admitted_binding(
        dirty: &mut PreparedDirtyState,
        snapshot: &Arc<PreparedServingSnapshot>,
        term: &TermId,
    ) -> PreparedServingBinding {
        dirty.last_selected_term = Some(term.clone());
        PreparedServingBinding {
            publication_id: dirty.publication_id,
            snapshot: snapshot.clone(),
            recovery_targets: BTreeSet::new(),
            forced_open_unavailable: dirty.open_epochs.keys().cloned().collect(),
        }
    }

    /// Consumes the directory binding so an outgoing term cannot be pinned by its own requester.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bind_requested<
        S: crate::ProductStorageAccess,
        C: ApplicationClock,
        P: RefreshPolicyProvider,
    >(
        &self,
        access: &S,
        runtime: &SharedRuntimeContext<C, P>,
        open_runtime: &OpenRuntimeSnapshotRegistry,
        directory: PreparedServingBinding,
        targets: &[TermCampusKey],
        read: PreparedRead,
        timeout: Duration,
    ) -> Result<Option<PreparedServingBinding>, PreparedServingError> {
        let term = targets
            .first()
            .ok_or(PreparedServingError::SnapshotUnavailable)?
            .term();
        let Some(local) = directory.local() else {
            return Ok(Some(directory));
        };
        let (repairing, revision, worker_free) = {
            let dirty = self.dirty_state()?;
            (
                dirty.worker.is_none()
                    && admission_blocked(&dirty, Some(&directory), Some(targets), read)
                    && !admission_blocked_for(
                        &dirty,
                        Some(&directory),
                        Some(targets),
                        read,
                        Some(term),
                    ),
                dirty.ranking_revision,
                dirty.worker.is_none(),
            )
        };
        if (local.fts.is_none() || local.ranking.revision != revision)
            && let Some(saved) = self
                .allocations
                .matching_ranking_capacity(&local.window, revision)
        {
            let checked = with_reader(access, |storage| {
                self.allocations
                    .verify_ranking_capacity(saved, storage, worker_free)
            });
            let dirty = self.dirty_state()?;
            if dirty.publication_id != directory.publication_id
                || dirty.ranking_revision != revision
            {
                return Ok(None);
            }
            self.count_budget(checked)?;
        }
        let scope = RequestedScope {
            repairing,
            repair_targets: directory.recovery_targets.clone(),
            window: Arc::downgrade(&local.window),
            coverage: RequestedScope::coverage(&local.window, term),
            term,
            targets,
            read,
        };
        drop(directory);
        let id = {
            let mut dirty = self.dirty_state()?;
            let current = self.snapshot_for_rebuild()?;
            let local = current
                .local()
                .ok_or(PreparedServingError::SupersededBuild)?;
            current.require_complete_ranking(read)?;
            if !scope.matches(&local.window)
                || admission_blocked_for(
                    &dirty,
                    Some(&current),
                    Some(targets),
                    read,
                    repairing.then_some(term),
                )
            {
                return Ok(None);
            }
            if !repairing
                && dirty.flights.is_empty()
                && current.resident_term() == Some(term)
                && targets.iter().all(|k| current.is_resident(k))
            {
                return Ok(Some(Self::admitted_binding(&mut dirty, &current, term)));
            }
            self.count_budget(dirty.check_capacity(local, term))?;
            if self.closed.load(Ordering::Acquire) {
                return Err(PreparedServingError::SnapshotRebuilding);
            }
            if let Some(tail) = dirty.flights.back_mut()
                && !matches!(tail.phase, FlightPhase::Finished(Err(_)))
                && !(repairing && matches!(tail.phase, FlightPhase::Finished(_)))
                && tail.term == *term
            {
                tail.waiters += 1;
                tail.id
            } else {
                let id = next_dirty_epoch(&mut dirty);
                dirty.flights.push_back(TermFlight {
                    id,
                    term: term.clone(),
                    waiters: 1,
                    phase: FlightPhase::Queued,
                });
                id
            }
        };
        let mut waiter = FlightWaiter {
            registry: self,
            id,
            leading: false,
        };
        let cancellation = self.dirty_state()?.foreground_cancel.clone();
        let builder = LocalBuilder {
            registry: self,
            runtime,
            open_runtime,
            cancellation: Some(&cancellation),
            isolate: true,
        };
        let mut dirty = self.dirty_state()?;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(PreparedServingError::SnapshotRebuilding);
            }
            if let Some(front) = dirty.flights.front_mut().filter(|f| f.id == id) {
                match &front.phase {
                    FlightPhase::Queued => {
                        let current = self.snapshot_for_rebuild()?;
                        current.require_complete_ranking(read)?;
                        if admission_blocked_for(
                            &dirty,
                            Some(&current),
                            Some(targets),
                            read,
                            repairing.then_some(term),
                        ) || !targets.iter().all(|k| {
                            current.is_ready(k)
                                || (repairing
                                    && current.source().targets.get(k).is_some_and(|g| g.ready))
                        }) {
                            return Ok(None);
                        }
                        if !repairing
                            && current.resident_term() == Some(term)
                            && targets.iter().all(|k| current.is_resident(k))
                        {
                            dirty.flights.front_mut().unwrap().phase =
                                FlightPhase::Finished(Ok(()));
                            continue;
                        }
                        if !current.local().is_some_and(|s| scope.matches(&s.window)) {
                            return Ok(None);
                        }
                        drop(current);
                        dirty.flights.front_mut().unwrap().phase = FlightPhase::Building;
                        waiter.leading = true;
                        drop(dirty);
                        let result = builder
                            .foreground(access, &scope, timeout)
                            .map_err(Arc::new);
                        dirty = self.dirty_state()?;
                        dirty.flights.front_mut().expect("enrolled leader").phase =
                            FlightPhase::Finished(result);
                        waiter.leading = false;
                        self.notify_admission_changed(&dirty);
                        continue;
                    }
                    FlightPhase::Finished(result) => {
                        if let Err(error) = result {
                            return match error.as_ref() {
                                PreparedServingError::SupersededBuild => Ok(None),
                                PreparedServingError::ResidentBudgetExceeded {
                                    estimated_bytes,
                                    ..
                                } => self
                                    .count_budget(ensure_prepared_resident_budget(*estimated_bytes))
                                    .map(|()| None),
                                PreparedServingError::SnapshotRebuilding
                                | PreparedServingError::RebuildCancelled
                                | PreparedServingError::TermDrainRequired
                                | PreparedServingError::LiveGenerationOverlap => {
                                    Err(PreparedServingError::SnapshotRebuilding)
                                }
                                _ => Err(PreparedServingError::SharedTermBuild(error.clone())),
                            };
                        }
                        let current = self.snapshot_for_rebuild()?;
                        current.require_complete_ranking(read)?;
                        if admission_blocked(&dirty, Some(&current), Some(targets), read)
                            || !targets.iter().all(|k| current.is_ready(k))
                        {
                            return if repairing
                                || scope
                                    .targets
                                    .iter()
                                    .any(|k| current.unavailable_targets().contains(k))
                                || !current.fts_healthy()
                            {
                                Err(PreparedServingError::SnapshotRebuilding)
                            } else {
                                Ok(None)
                            };
                        }
                        if !current
                            .local()
                            .is_some_and(|s| scope.claimed_scope_matches(&s.window))
                        {
                            return Ok(None);
                        }
                        if current.resident_term() == Some(term)
                            && targets.iter().all(|key| current.is_resident(key))
                        {
                            return Ok(Some(Self::admitted_binding(&mut dirty, &current, term)));
                        }
                        return Ok(None);
                    }
                    FlightPhase::Building => {}
                }
            }
            dirty = self
                .dirty_changed
                .wait(dirty)
                .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        }
    }
}

impl<C: ApplicationClock, P: RefreshPolicyProvider> LocalBuilder<'_, C, P> {
    fn foreground<S: crate::ProductStorageAccess>(
        &self,
        access: &S,
        scope: &RequestedScope<'_>,
        timeout: Duration,
    ) -> Result<(), PreparedServingError> {
        let mut counted = false;
        let mut probe_first = false;
        let mut remaining = timeout;
        let mut retried_unpinned = false;
        loop {
            check_prepared_rebuild_cancellation(self.cancellation)?;
            let observed_releases = self.registry.allocations.releases.load(Ordering::Acquire);
            match self.foreground_attempt(access, scope, timeout, &mut counted, &mut probe_first) {
                Ok(true) => return Ok(()),
                Ok(false) => continue,
                Err(PreparedServingError::CheckpointHandoffRequired) => {
                    {
                        let _writer = self.registry.writer();
                        self.finish_handoff(access, None)?;
                    }
                    self.refresh(
                        access,
                        LocalRefresh::QueryDirectory(scope.targets, scope.read),
                        None,
                    )?;
                    return Err(PreparedServingError::SupersededBuild);
                }
                Err(PreparedServingError::LiveGenerationOverlap) => {
                    self.registry.wait_for_space(
                        observed_releases,
                        &mut remaining,
                        &mut retried_unpinned,
                        self.cancellation,
                    )?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn foreground_attempt<S: crate::ProductStorageAccess>(
        &self,
        access: &S,
        scope: &RequestedScope<'_>,
        timeout: Duration,
        counted: &mut bool,
        probe_first: &mut bool,
    ) -> Result<bool, PreparedServingError> {
        let registry = self.registry;
        let writer = registry.writer();
        let expected = registry.snapshot_for_rebuild()?;
        let base = expected
            .local()
            .ok_or(PreparedServingError::SupersededBuild)?;
        let term = scope.term;
        let repair_term = scope.repairing.then_some(term);
        if scope.repairing {
            let calendar =
                RutgersTermWindow::at(self.runtime.now(), RutgersTermWindowScope::Local)?;
            if !calendar.visible_terms().iter().any(|e| e.term() == term)
                || !scope.targets.iter().all(|key| {
                    key.term() == term
                        && is_product_campus(key.campus().as_str())
                        && base.window.covers(key)
                        && base.window.source.targets.get(key).is_none_or(|g| g.ready)
                        && (base.window.discovered_targets.contains(key)
                            || base.window.is_ready(key)
                            || base.window.unavailable_targets.contains(key))
                        && (base.window.is_ready(key)
                            || base.window.unavailable_targets.contains(key)
                            || base.window.fts_failed_targets.contains(key)
                            || base.window.fts_failed)
                })
            {
                return Err(PreparedServingError::SupersededBuild);
            }
        }
        if !scope.repairing && !scope.matches(&base.window) {
            return Err(PreparedServingError::SupersededBuild);
        }
        let dirty = registry.dirty_state()?;
        if admission_blocked_for(
            &dirty,
            (!(scope.repairing && base.window.rebuilding_discovery)).then_some(expected.as_ref()),
            Some(scope.targets),
            scope.read,
            repair_term,
        ) {
            return Err(PreparedServingError::SupersededBuild);
        }
        dirty.check_capacity(base, term)?;
        let revision = TermRevision::capture(&dirty, term);
        let recoveries = dirty.recoveries(false, |s| match s {
            CatalogScope::Target(k) | CatalogScope::HeavyTarget(k) => k.term() == term,
            CatalogScope::Fts => true,
            CatalogScope::Discovery => false,
        });
        let recover_partition =
            !base.window.fts_failed_targets.is_empty() || base.window.fts_failed;
        let lease = dirty.lease.clone();
        drop(dirty);
        if scope.repairing
            && scope
                .targets
                .iter()
                .any(|k| !base.window.source.targets.contains_key(k))
        {
            with_reader(access, |storage| {
                storage.with_catalog_read(|read| {
                    for k in scope
                        .targets
                        .iter()
                        .filter(|k| !base.window.source.targets.contains_key(*k))
                    {
                        if !read.state(k)?.complete.ready {
                            return Err(PreparedServingError::SupersededBuild);
                        }
                    }
                    Ok(())
                })
            })?;
        }
        if base.resident.as_ref().is_some_and(|r| &r.term != term) {
            registry.install_snapshot(
                Some(&expected),
                PreparedServingSnapshot::local_snapshot(base.without_term()?),
                None,
                None,
                LocalInstall {
                    revision: Some(&revision),
                    admission: Some((scope.targets, scope.read)),
                    repair_term,
                    ..Default::default()
                },
            )?;
            return Ok(false);
        }
        if base.resident.is_none() && lease.strong_count() > 0 {
            drop(expected);
            drop(writer);
            registry
                .allocations
                .wait(&lease, timeout, &registry.closed)?;
            return Ok(false);
        }
        if !*counted {
            registry.builds_started.fetch_add(1, Ordering::Relaxed);
            *counted = true;
        }
        let rebuild = registry.local_rebuild();
        let mut proof = ComponentVerification::default();
        let mut ranking_stage = None;
        let mut refresh_rank = |storage: &OperationalStorage, local: &mut PreparedLocalSnapshot| {
            let result = local.refresh_fts(
                storage,
                Some(base),
                revision.ranking,
                self.isolate,
                self.cancellation,
                registry,
            );
            if matches!(result, Err(PreparedServingError::RankingDirectoryRequired)) {
                ranking_stage = Some(local.without_ranking()?);
            }
            result
        };
        if std::mem::take(probe_first) && scope.repairing && base.resident.is_none() {
            let keys = base
                .window
                .heavy_failures
                .keys()
                .filter(|key| key.term() == term)
                .cloned()
                .collect();
            let verified = with_reader(access, |storage| {
                let checked = self.probe_masked(storage, base, &keys, &mut proof)?;
                if checked.is_empty() {
                    return Ok(None);
                }
                let attempted: BTreeSet<_> = checked.keys().cloned().collect();
                let mut window = PreparedWindowIndex::read_reserved(
                    storage,
                    self.runtime.now(),
                    Some(&base.window),
                    self.isolate,
                    self.cancellation,
                    Some(&attempted),
                    Some(&attempted),
                    &DirectoryReservation::new(registry, Some(base), true),
                )?;
                for (key, failure) in &checked {
                    if proof.deferred_probes.contains(key) {
                        continue;
                    }
                    if base.window.source.targets.get(key) != window.source.targets.get(key)
                        || base.window.open.get(key) != window.open.get(key)
                    {
                        return Err(PreparedServingError::PublicationChanged);
                    }
                    if !proof.catalogs.contains(key) && failure.catalog.is_some() {
                        window.record_heavy_failure(key, HeavyComponent::Catalog);
                    }
                    if !proof.overlays.contains(key) && failure.open.is_some() {
                        window.record_heavy_failure(key, HeavyComponent::Open);
                    }
                }
                window.finish()?;
                let mut dir = PreparedLocalSnapshot::from_parts(
                    window.share(Some(&base.window)),
                    None,
                    LocalRanking::default(),
                    None,
                )?;
                if dir.same_ranking_failures(base) {
                    dir.inherit_fts(base, base.ranking.revision)?;
                } else {
                    refresh_rank(storage, &mut dir)?.finish(
                        storage,
                        &dir,
                        self.isolate,
                        self.cancellation,
                    )?;
                    proof.ranking = true;
                }
                Ok(Some(dir.without_term()?))
            });
            let verified = match verified {
                Err(PreparedServingError::RankingDirectoryRequired) => {
                    drop(rebuild);
                    registry.stage_directory(
                        Some(expected),
                        ranking_stage.take().expect("verified ranking directory"),
                        None,
                        None,
                        LocalInstall {
                            revision: Some(&revision),
                            retry_overlap: true,
                            ..Default::default()
                        },
                    )?;
                    return Ok(false);
                }
                Err(PreparedServingError::FtsMaskRetirementRequired {
                    failed,
                    incomplete,
                    targets,
                    revision,
                    catalogs,
                    scan_stamp: source,
                }) => {
                    drop(rebuild);
                    drop(expected);
                    self.apply_verified_mask(
                        access,
                        None,
                        RankingMask {
                            global: failed,
                            incomplete,
                            partitions: targets,
                            catalogs,
                        },
                        revision,
                        source,
                    )?;
                    return Ok(false);
                }
                Err(PreparedServingError::DirectoryRetirementRequired { discard }) => {
                    drop(rebuild);
                    self.retire_directory(
                        access,
                        expected,
                        LocalRefresh::QueryDirectory(scope.targets, scope.read),
                        None,
                        &discard,
                    )?;
                    return Ok(false);
                }
                other => other?,
            };
            if let Some(directory) = verified {
                let ready = scope.targets.iter().all(|k| directory.window.is_ready(k));
                drop(rebuild);
                registry.stage_directory(
                    Some(expected),
                    directory,
                    None,
                    None,
                    LocalInstall {
                        revision: Some(&revision),
                        recoveries: Some(&recoveries),
                        proof: Some(&proof),
                        retry_overlap: true,
                        ..Default::default()
                    },
                )?;
                return if ready {
                    Ok(false)
                } else {
                    Err(PreparedServingError::SnapshotRebuilding)
                };
            }
        }
        let reading = with_reader(access, |storage| {
            let repair_directory = (scope.repairing && !recoveries.is_empty())
                || (recover_partition
                    && (base.window.fts_failed
                        || scope
                            .targets
                            .iter()
                            .any(|k| base.window.fts_failed_targets.contains(k))));
            let mut local = if repair_directory {
                let verify: BTreeSet<_> = product_target_keys(term).into_iter().collect();
                let w = PreparedWindowIndex::read_reserved(
                    storage,
                    self.runtime.now(),
                    Some(&base.window),
                    self.isolate,
                    self.cancellation,
                    Some(&verify),
                    Some(&verify),
                    &DirectoryReservation::new(registry, Some(base), scope.repairing),
                )?;
                let mut fresh = PreparedLocalSnapshot::from_parts(
                    w.share(Some(&base.window)),
                    None,
                    LocalRanking::default(),
                    None,
                )?;
                if base.fts.is_some()
                    && !recover_partition
                    && base.ranking.revision == revision.ranking
                    && fresh.same_ranking_failures(base)
                {
                    fresh.inherit_fts(base, revision.ranking)?;
                }
                fresh
            } else {
                base.without_term()?
            };
            if local.fts.is_none()
                || recover_partition
                || local.ranking.revision != revision.ranking
            {
                refresh_rank(storage, &mut local)?.finish(
                    storage,
                    &local,
                    self.isolate,
                    self.cancellation,
                )?;
                proof.ranking = true;
            }
            let keys = product_target_keys(term);
            local.capture_term_open(storage, &keys, self.isolate)?;
            let directory = local.without_term()?;
            let lease = base
                .resident
                .as_ref()
                .map(|r| r.lease.clone())
                .unwrap_or_else(|| Arc::new(TermLease(registry.allocations.clone())));
            let result = self.build_term(
                storage,
                local,
                Some(base),
                BuildTargets::Term(&keys),
                lease,
                &mut proof,
            );
            Ok((directory, result))
        });
        drop(rebuild);
        let (directory, result) = match reading {
            Err(PreparedServingError::RankingDirectoryRequired) => {
                registry.stage_directory(
                    Some(expected),
                    ranking_stage.expect("verified ranking directory"),
                    None,
                    None,
                    LocalInstall {
                        revision: Some(&revision),
                        retry_overlap: true,
                        ..Default::default()
                    },
                )?;
                return Ok(false);
            }
            Err(PreparedServingError::FtsMaskRetirementRequired {
                failed,
                incomplete,
                targets,
                revision,
                catalogs,
                scan_stamp: source,
            }) => {
                drop(expected);
                self.apply_verified_mask(
                    access,
                    None,
                    RankingMask {
                        global: failed,
                        incomplete,
                        partitions: targets,
                        catalogs,
                    },
                    revision,
                    source,
                )?;
                return Ok(false);
            }
            Err(PreparedServingError::DirectoryRetirementRequired { discard }) => {
                self.retire_directory(
                    access,
                    expected,
                    LocalRefresh::QueryDirectory(scope.targets, scope.read),
                    None,
                    &discard,
                )?;
                return Ok(false);
            }
            Err(PreparedServingError::TermDrainRequired)
                if base.fts.is_some() || base.ranking.signatures.is_some() =>
            {
                let checkpoint = base.without_ranking()?;
                registry.stage_directory(
                    Some(expected),
                    checkpoint,
                    None,
                    None,
                    LocalInstall {
                        revision: Some(&revision),
                        retry_overlap: true,
                        ..Default::default()
                    },
                )?;
                return Ok(false);
            }
            other => other?,
        };
        let controls = LocalInstall {
            revision: Some(&revision),
            recoveries: Some(&recoveries),
            proof: Some(&proof),
            retry_overlap: true,
            ..Default::default()
        };
        match result {
            Ok(candidate) => match registry.publish_candidate(
                Some(expected),
                candidate,
                None,
                None,
                LocalInstall {
                    built: true,
                    ..controls
                },
            ) {
                Ok(RefreshStep::Published(_)) => Ok(true),
                Ok(RefreshStep::Resume) => Ok(false),
                Err(PreparedServingError::PublicationChanged) => {
                    Err(PreparedServingError::SupersededBuild)
                }
                Err(e) => Err(e),
            },
            Err(PreparedServingError::ResidentBudgetExceeded {
                estimated_bytes,
                budget_bytes,
            }) => {
                registry.stage_directory(
                    Some(expected),
                    directory,
                    None,
                    None,
                    LocalInstall {
                        rejection: Some((term, estimated_bytes)),
                        ..controls
                    },
                )?;
                Err(PreparedServingError::ResidentBudgetExceeded {
                    estimated_bytes,
                    budget_bytes,
                })
            }
            Err(PreparedServingError::TermDrainRequired) => {
                let distinct = base.can_reduce_overlap(&directory);
                if !distinct {
                    return Err(PreparedServingError::LiveGenerationOverlap);
                }
                *probe_first = scope.repairing;
                let staged_proof = ComponentVerification {
                    ranking: proof.ranking,
                    ..Default::default()
                };
                registry.stage_directory(
                    Some(expected),
                    directory,
                    None,
                    None,
                    LocalInstall {
                        proof: Some(&staged_proof),
                        ..controls
                    },
                )?;
                Ok(false)
            }
            Err(PreparedServingError::PublicationChanged) => {
                let keys = product_target_keys(term);
                let dirty = registry.dirty_state()?;
                let changed = !revision.matches(&dirty);
                let blocked = admission_blocked_for(
                    &dirty,
                    Some(&expected),
                    Some(&keys),
                    PreparedRead::CatalogAndOpen,
                    repair_term,
                );
                drop(dirty);
                drop(expected);
                drop(writer);
                if blocked {
                    drop(registry.query_directory(
                        Some(&keys),
                        PreparedRead::CatalogAndOpen,
                        timeout,
                        repair_term,
                    )?);
                }
                Err(if changed || blocked {
                    PreparedServingError::SupersededBuild
                } else {
                    PreparedServingError::PublicationChanged
                })
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum LocalRefresh<'a> {
    Full,
    QueryDirectory(&'a [TermCampusKey], PreparedRead),
    Open(
        &'a [TermCampusKey],
        Option<&'a BTreeMap<TermCampusKey, BTreeSet<u64>>>,
    ),
}

impl LocalRefresh<'_> {
    fn requires_resident(
        &self,
        term: &TermId,
        dirty: &PreparedDirtyState,
        worker: Option<WorkerBuild<'_>>,
    ) -> bool {
        match self {
            Self::QueryDirectory(..) => false,
            Self::Open(keys, _) => keys.iter().any(|k| k.term() == term),
            Self::Full => worker.and_then(|w| w.full_epochs).is_none_or(|ids| {
                ids.iter()
                    .filter_map(|id| dirty.full_epochs.get(id))
                    .any(|ticket| match &ticket.scope {
                        CatalogScope::Discovery => true,
                        CatalogScope::Target(k) | CatalogScope::HeavyTarget(k) => k.term() == term,
                        CatalogScope::Fts => false,
                    })
            }),
        }
    }
}
struct RefreshResult {
    retry_directory: bool,
    snapshot: PreparedLocalSnapshot,
    built: bool,
    rejection: Option<(TermId, u64)>,
    defer: Option<TermId>,
    full_directory: bool,
}

impl RefreshResult {
    fn stage_for_ranking(
        local: &PreparedLocalSnapshot,
        term: Option<&TermId>,
    ) -> Result<Option<Self>, PreparedServingError> {
        Ok(Some(Self {
            retry_directory: true,
            snapshot: local.without_ranking()?,
            built: false,
            rejection: None,
            defer: term.cloned(),
            full_directory: true,
        }))
    }
}

enum OpenUpdate {
    Inactive,
    Overlay(PreparedLocalSnapshot),
    Directory,
    Term,
}

enum RefreshStep {
    Published(Arc<PreparedServingSnapshot>),
    Resume,
}

impl PreparedLocalSnapshot {
    fn without_ranking(&self) -> Result<Self, PreparedServingError> {
        Self::from_parts(
            self.window.clone(),
            None,
            LocalRanking {
                revision: self.ranking.revision,
                needs_verification: true,
                ..LocalRanking::default()
            },
            None,
        )
    }

    fn same_ranking_failures(&self, old: &Self) -> bool {
        self.window.incomplete_ranking == old.window.incomplete_ranking
            && self.window.fts_failed == old.window.fts_failed
            && self.window.fts_failed_targets == old.window.fts_failed_targets
    }

    fn inherit_fts(&mut self, old: &Self, revision: u64) -> Result<(), PreparedServingError> {
        debug_assert!(self.same_ranking_failures(old));
        self.ranking = LocalRanking {
            revision,
            ..old.ranking.clone()
        };
        self.fts.clone_from(&old.fts);
        self.resident_estimated_bytes = Self::estimate(
            &self.window,
            self.fts.as_deref(),
            &self.ranking,
            self.resident.as_ref(),
        );
        ensure_prepared_resident_budget(self.resident_estimated_bytes)
    }

    fn same_resident_inputs(&self, old: &Self, resident: &PreparedResidentTerm) -> bool {
        product_target_keys(&resident.term).iter().all(|k| {
            self.window.is_ready(k) == resident.foundation.catalogs.contains_key(k)
                && (!self.window.is_ready(k) || self.resident_input_matches(old, k))
        })
    }

    fn resident_input_matches(&self, old: &Self, k: &TermCampusKey) -> bool {
        self.window.is_ready(k)
            && self.window.source.targets.get(k) == old.window.source.targets.get(k)
            && self.window.fts_failed == old.window.fts_failed
            && self.ranking.partition(k) == old.ranking.partition(k)
    }
}

impl<C: ApplicationClock, P: RefreshPolicyProvider> LocalBuilder<'_, C, P> {
    fn finish_handoff<S: crate::ProductStorageAccess>(
        &self,
        access: &S,
        worker: Option<WorkerBuild<'_>>,
    ) -> Result<(), PreparedServingError> {
        let registry = self.registry;
        let mut guard = registry.checkout_directory()?;
        let carry = guard.carry.as_mut().unwrap();
        let window = loop {
            check_prepared_rebuild_cancellation(self.cancellation)?;
            let reservation = DirectoryReservation::detached(registry, carry);
            let result = with_reader(access, |db| {
                PreparedWindowIndex::read_checkpoint(
                    db,
                    self.runtime.now(),
                    self.isolate,
                    self.cancellation,
                    &reservation,
                    &mut carry.window,
                )
            });
            match result {
                Err(PreparedServingError::TermDrainRequired)
                    if carry.fts.is_some() || carry.ranking.signatures.is_some() =>
                {
                    carry.fts = None;
                    carry.ranking = LocalRanking {
                        revision: carry.ranking.revision,
                        needs_verification: true,
                        ..Default::default()
                    };
                }
                other => break other?,
            }
        };
        guard.working = Some(Arc::new(window));
        let window = guard.working.as_ref().unwrap();
        let next = PreparedLocalSnapshot::from_parts(
            window.clone(),
            carry.fts.clone(),
            carry.ranking.clone(),
            None,
        )?;
        check_prepared_rebuild_cancellation(self.cancellation)?;
        let mut dirty = registry.dirty_state()?;
        let mut slot = registry
            .current
            .write()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        if dirty.commit_revision != guard.revision {
            return Err(PreparedServingError::PublicationChanged);
        }
        if dirty.publication_id != guard.publication
            || !dirty.directory_closed
            || slot.is_some()
            || worker.is_some_and(|w| {
                w.generation != dirty.worker_generation || registry.closed.load(Ordering::Acquire)
            })
        {
            return Err(PreparedServingError::SupersededBuild);
        }
        let next = Arc::new(PreparedServingSnapshot::local_snapshot(next));
        registry.allocations.reserve(&next, None, &[], true)?;
        dirty.live_snapshots.push(Arc::downgrade(&next));
        advance_revision(&mut dirty.publication_id);
        dirty.staged_revision = Some(guard.revision);
        *slot = Some(next);
        guard.carry = None;
        registry.notify_admission_changed(&dirty);
        Ok(())
    }

    pub(super) fn refresh<S: crate::ProductStorageAccess>(
        &self,
        access: &S,
        action: LocalRefresh<'_>,
        worker: Option<WorkerBuild<'_>>,
    ) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError> {
        let registry = self.registry;
        let mut remaining = PREPARED_REQUEST_ADMISSION_WAIT;
        let mut retried_unpinned = false;
        loop {
            check_prepared_rebuild_cancellation(self.cancellation)?;
            let writer = registry.writer();
            let expected = registry.snapshot_for_rebuild().ok();
            let (resume, lease, wait_for_term) = {
                let dirty = registry.dirty_state()?;
                (
                    dirty.resume_term.clone(),
                    dirty.lease.clone(),
                    dirty
                        .resume_term
                        .as_ref()
                        .is_some_and(|t| action.requires_resident(t, &dirty, worker)),
                )
            };
            if wait_for_term
                && expected
                    .as_ref()
                    .is_none_or(|s| s.resident_term().is_none())
                && lease.strong_count() > 0
            {
                drop(expected);
                drop(writer);
                registry.allocations.wait(
                    &lease,
                    PREPARED_REQUEST_ADMISSION_WAIT,
                    &registry.closed,
                )?;
                continue;
            }
            let observed_releases = registry.allocations.releases.load(Ordering::Acquire);
            let retry_checkpoint =
                expected.is_none() && registry.dirty_state()?.directory_retry.is_some();
            let mut result = if retry_checkpoint {
                self.finish_handoff(access, worker)
                    .map(|_| RefreshStep::Resume)
            } else {
                self.refresh_once(access, action, worker, expected, resume.as_ref())
            };
            if let Err(PreparedServingError::FtsMaskRetirementRequired {
                failed,
                incomplete,
                targets,
                catalogs,
                revision,
                scan_stamp: source,
            }) = result
            {
                result = self
                    .apply_verified_mask(
                        access,
                        worker,
                        RankingMask {
                            global: failed,
                            incomplete,
                            partitions: targets,
                            catalogs,
                        },
                        revision,
                        source,
                    )
                    .map(|_| RefreshStep::Resume);
            }
            if matches!(result, Err(PreparedServingError::CheckpointHandoffRequired)) {
                result = self
                    .finish_handoff(access, worker)
                    .map(|_| RefreshStep::Resume);
            }
            if let Err(PreparedServingError::DirectoryRetirementRequired { ref discard }) = result {
                let old = registry.snapshot_for_rebuild()?;
                match self.retire_directory(access, old, action, worker, discard) {
                    Ok(_) => continue,
                    Err(error) => result = Err(error),
                }
            }
            if !matches!(
                result,
                Err(PreparedServingError::LiveGenerationOverlap
                    | PreparedServingError::TermDrainRequired)
            ) {
                match registry.count_budget(result)? {
                    RefreshStep::Published(snapshot) => return Ok(snapshot),
                    RefreshStep::Resume => continue,
                }
            }
            let expected = registry.snapshot_for_rebuild().ok();
            if matches!(result, Err(PreparedServingError::TermDrainRequired)) {
                let base = expected
                    .as_deref()
                    .and_then(PreparedServingSnapshot::local)
                    .ok_or(PreparedServingError::SnapshotRebuilding)?;
                let (directory, term) = if let Some(r) = &base.resident {
                    (base.without_term()?, Some(r.term.clone()))
                } else if base.fts.is_some() || base.ranking.signatures.is_some() {
                    (base.without_ranking()?, None)
                } else {
                    return Err(PreparedServingError::SnapshotRebuilding);
                };
                let needs_restore = {
                    let dirty = registry.dirty_state()?;
                    term.as_ref()
                        .is_some_and(|t| action.requires_resident(t, &dirty, worker))
                };
                registry.install_snapshot(
                    expected.as_ref(),
                    PreparedServingSnapshot::local_snapshot(directory),
                    None,
                    worker.map(|w| WorkerBuild {
                        full_epochs: None,
                        ..w
                    }),
                    LocalInstall {
                        defer_term: term.as_ref(),
                        needs_restore,
                        ..Default::default()
                    },
                )?;
            }
            drop(expected);
            drop(writer);
            if matches!(result, Err(PreparedServingError::LiveGenerationOverlap)) {
                registry.wait_for_space(
                    observed_releases,
                    &mut remaining,
                    &mut retried_unpinned,
                    self.cancellation,
                )?;
            }
        }
    }

    fn update_ranking(
        &self,
        storage: &OperationalStorage,
        local: &mut PreparedLocalSnapshot,
        old: &PreparedLocalSnapshot,
        revision: u64,
        force: bool,
    ) -> Result<Option<FtsVerification>, PreparedServingError> {
        let matching_sources = old.ranking.targets.len() == local.window.source.targets.len()
            && old.ranking.targets.iter().all(|(k, g)| {
                local
                    .window
                    .source
                    .targets
                    .get(k)
                    .is_some_and(|next| g.same_catalog_source(next))
            });
        if !force
            && old.ranking.revision == revision
            && matching_sources
            && local.same_ranking_failures(old)
            && !old.window.fts_failed
        {
            match local.inherit_fts(old, revision) {
                Ok(()) => return Ok(None),
                Err(PreparedServingError::ResidentBudgetExceeded { .. }) => {
                    local.fts = None;
                    local.ranking = LocalRanking::default();
                }
                Err(e) => return Err(e),
            }
        }
        local
            .refresh_fts(
                storage,
                Some(old),
                revision,
                self.isolate,
                self.cancellation,
                self.registry,
            )
            .map(Some)
    }

    fn open_requires_directory(
        &self,
        storage: &OperationalStorage,
        base: &PreparedLocalSnapshot,
        key: &TermCampusKey,
    ) -> Result<bool, PreparedServingError> {
        if !base.window.covers(key) {
            return Ok(false);
        }
        match storage
            .complete_target_snapshot_state(key)
            .map_err(PreparedServingError::from)
        {
            Ok(state) => Ok(!base.window.source.targets.contains_key(key)
                || state.ready != base.window.is_ready(key)),
            Err(error) if self.isolate && error.is_source_integrity_failure() => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn update_open_targets(
        &self,
        storage: &mut OperationalStorage,
        base: &PreparedLocalSnapshot,
        keys: &[TermCampusKey],
        active: &TermId,
        flight: Option<&TermId>,
        metadata_due: &BTreeSet<TermCampusKey>,
    ) -> Result<OpenUpdate, PreparedServingError> {
        let mut overlays = Vec::new();
        let mut changed = Vec::new();
        for key in keys {
            if self.open_requires_directory(storage, base, key)? {
                return Ok(OpenUpdate::Directory);
            }
            if base
                .resident
                .as_ref()
                .is_some_and(|r| r.foundation.catalogs.contains_key(key))
            {
                overlays.push(key.clone());
            } else if active == key.term()
                || flight == Some(key.term())
                || metadata_due.contains(key)
            {
                changed.push((key.clone(), WindowOpenState::read(storage, key)?));
            }
        }
        if overlays.is_empty() && changed.is_empty() {
            return Ok(OpenUpdate::Inactive);
        }
        let mut local = base.clone();
        if !changed.is_empty() {
            let window = Arc::make_mut(&mut local.window);
            window.open.extend(changed);
            window.finish()?;
        }
        let updated = if overlays.is_empty() {
            PreparedLocalSnapshot::from_parts(
                local.window,
                local.fts,
                local.ranking,
                local.resident,
            )
        } else {
            local.replace_overlays(storage, self.runtime, self.open_runtime, &overlays, base)
        };
        match updated {
            // Reassemble against a freshly verified directory so an intrinsic excess
            // can retire this receipt and retain its generation-keyed capacity result.
            Err(PreparedServingError::ResidentBudgetExceeded { .. }) if base.resident.is_some() => {
                Ok(OpenUpdate::Directory)
            }
            Err(e) if self.isolate && e.is_source_integrity_failure() => Ok(OpenUpdate::Term),
            result => result.map(OpenUpdate::Overlay),
        }
    }

    fn apply_verified_mask<S: crate::ProductStorageAccess>(
        &self,
        access: &S,
        worker: Option<WorkerBuild<'_>>,
        mask: RankingMask,
        revision: u64,
        source: Option<[u8; 32]>,
    ) -> Result<(), PreparedServingError> {
        let registry = self.registry;
        let base = registry.snapshot_for_rebuild()?;
        let id = registry.expected_publication(&base)?;
        with_reader(access, |db| {
            verify_scan_stamp(db, source, self.isolate, self.cancellation)?;
            if verify_ranking_catalogs(db, &base.source().targets, self.isolate, self.cancellation)?
                != mask.catalogs
            {
                return Err(PreparedServingError::PublicationChanged);
            }
            Ok(())
        })?;
        drop(base);
        let mut dirty = registry.dirty_state()?;
        let mut slot = registry
            .current
            .write()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        if dirty.publication_id != id
            || dirty.ranking_revision != revision
            || worker.is_some_and(|w| {
                w.generation != dirty.worker_generation || registry.closed.load(Ordering::Acquire)
            })
        {
            return Err(PreparedServingError::PublicationChanged);
        }
        let current = slot
            .as_ref()
            .and_then(|s| s.local())
            .ok_or(PreparedServingError::SupersededBuild)?;
        let Some(plan) = current.window.ranking_mask(&mask)? else {
            if current.resident.is_none()
                && current.fts.is_none()
                && current.ranking.signatures.is_none()
            {
                return Err(PreparedServingError::SupersededBuild);
            }
            let term = current.resident.as_ref().map(|r| r.term.clone());
            let directory = current.without_ranking()?;
            drop(slot);
            drop(dirty);
            return registry
                .stage_directory(
                    None,
                    directory,
                    None,
                    worker.map(|w| WorkerBuild {
                        full_epochs: None,
                        ..w
                    }),
                    LocalInstall {
                        stage_expected: Some(id),
                        defer_term: term.as_ref(),
                        needs_restore: term.is_some(),
                        retry_overlap: true,
                        ..Default::default()
                    },
                )
                .map(drop);
        };
        if Arc::strong_count(&current.window) != 1
            || (plan.changes_payload && Arc::strong_count(&current.window.payload) != 2)
        {
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        let ranking = LocalRanking {
            revision,
            needs_verification: true,
            ..Default::default()
        };
        let projection = RankingProjection::directory(&ranking);
        let size = projection.peak(&LiveLocalBytes::default(), &current.window, Some(&plan));
        ensure_prepared_resident_budget(size)?;
        // The writer reservation excludes other builders, and dirty/current exclude publication.
        // Older pins can only disappear between this reservation and installation.
        let mut retained = LiveLocalBytes::default();
        for w in registry.allocations.older(Some(current)) {
            if let Some(older) = w.upgrade() {
                retained.add(&older);
            }
        }
        let peak = projection.peak(&retained, &current.window, Some(&plan));
        if peak > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        check_prepared_rebuild_cancellation(self.cancellation)?;
        let mut value = registry
            .allocations
            .take_exclusive_local(&mut slot, &mut dirty)?;
        let install = |s: PreparedLocalSnapshot,
                       dirty: &mut PreparedDirtyState,
                       slot: &mut Option<Arc<PreparedServingSnapshot>>| {
            let inner = Arc::new(s);
            inner.lifetime.register(&registry.allocations.releases);
            registry
                .allocations
                .live
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(Arc::downgrade(&inner));
            let next = Arc::new(PreparedServingSnapshot(SnapshotData::Local(inner)));
            dirty.live_snapshots.push(Arc::downgrade(&next));
            *slot = Some(next);
        };
        value.window = match PreparedWindowIndex::mask_exclusive(value.window, plan) {
            Ok(window) => window,
            Err(original) => {
                value.window = original;
                install(value, &mut dirty, &mut slot);
                return Err(PreparedServingError::LiveGenerationOverlap);
            }
        };
        let resume = value.resident.take().map(|r| r.term);
        value.fts = None;
        value.ranking = ranking;
        value.resident_estimated_bytes = size;
        install(value, &mut dirty, &mut slot);
        if let Some(term) = resume {
            dirty.resume_term = Some(term);
            dirty.resume_required = true;
            advance_revision(&mut dirty.selection_epoch);
        }
        advance_revision(&mut dirty.publication_id);
        dirty.staged_revision = dirty
            .staged_revision
            .filter(|r| *r == dirty.commit_revision);
        registry.install_recovery_gates(&mut dirty, slot.as_ref().unwrap())?;
        registry
            .allocations
            .peak_bytes
            .fetch_max(peak, Ordering::Relaxed);
        registry.notify_admission_changed(&dirty);
        Ok(())
    }

    // A committed directory refresh can relinquish the old selector before projecting its
    // replacement. Keep source evidence and reusable summaries in a non-admissible checkpoint.
    // If verification fails or is cancelled, the next writer can resume from this checkpoint.
    fn retire_directory<S: crate::ProductStorageAccess>(
        &self,
        access: &S,
        expected: Arc<PreparedServingSnapshot>,
        action: LocalRefresh<'_>,
        worker: Option<WorkerBuild<'_>>,
        discard: &BTreeSet<TermCampusKey>,
    ) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError> {
        let Some(base) = expected.local() else {
            return Ok(expected);
        };
        if base.window.rebuilding_discovery {
            return Ok(expected);
        }
        let identity = self.registry.expected_publication(&expected)?;
        let rollover = matches!(action, LocalRefresh::Open(..))
            && RutgersTermWindow::at(self.runtime.now(), RutgersTermWindowScope::Local)?
                .current_term()
                != &base.window.current_term;
        let (receipts, commit_revision) = {
            let dirty = self.registry.dirty_state()?;
            let mut receipts = Vec::new();
            if let LocalRefresh::Open(requested, epochs) = action {
                for k in requested {
                    if let Some(active) = dirty.open_epochs.get(k) {
                        for (id, phase) in active {
                            if matches!(phase,OpenPhase::Committed{may_enable_readiness} if *may_enable_readiness || rollover)
                                && epochs.is_none_or(|batch| {
                                    batch.get(k).is_some_and(|ids| ids.contains(id))
                                })
                            {
                                receipts.push((Some(k.clone()), *id));
                            }
                        }
                    }
                }
            } else {
                for (id, ticket) in &dirty.full_epochs {
                    if ticket.phase != DirtyPhase::Committed
                        || worker
                            .and_then(|w| w.full_epochs)
                            .is_some_and(|ids| !ids.contains(id))
                    {
                        continue;
                    }
                    if !matches!(
                        ticket.scope,
                        CatalogScope::Discovery | CatalogScope::Target(_)
                    ) {
                        continue;
                    }
                    if let LocalRefresh::QueryDirectory(keys, _) = action
                        && !(ticket.automatic
                            && matches!(&ticket.scope,CatalogScope::Target(k) if keys.contains(k)))
                    {
                        continue;
                    }
                    receipts.push((None, *id));
                }
            }
            (receipts, dirty.commit_revision)
        };
        let synchronous = receipts.is_empty()
            && worker.is_none()
            && matches!(action, LocalRefresh::Full | LocalRefresh::Open(_, None));
        if synchronous
            && !with_reader(access, |db| match action {
                LocalRefresh::Open(keys, None) => {
                    if rollover {
                        return Ok(true);
                    }
                    for key in keys {
                        if self.open_requires_directory(db, base, key)? {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                _ => base.window.source_changed(db, self.runtime.now()),
            })?
        {
            return Err(PreparedServingError::PublicationChanged);
        }
        if receipts.is_empty() && !synchronous {
            return Err(if base.resident.is_some() {
                PreparedServingError::TermDrainRequired
            } else {
                PreparedServingError::LiveGenerationOverlap
            });
        }
        drop(expected);
        let mut dirty = self.registry.dirty_state()?;
        let mut slot = self
            .registry
            .current
            .write()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        let old = slot.as_ref().ok_or(PreparedServingError::SupersededBuild)?;
        let still_rollover = rollover
            && RutgersTermWindow::at(self.runtime.now(), RutgersTermWindowScope::Local)?
                .current_term()
                != &old.local().unwrap().window.current_term;
        if dirty.publication_id != identity || (synchronous && (dirty.commit_revision != commit_revision || (rollover && !still_rollover)))
            || !receipts.iter().all(|(key, id)| match key {
                Some(k) => {
                    matches!(dirty.open_epochs.get(k).and_then(|active|active.get(id)),
                        Some(OpenPhase::Committed{may_enable_readiness}) if *may_enable_readiness || still_rollover)
                }
                None => dirty
                    .full_epochs
                    .get(id)
                    .is_some_and(|t| t.phase == DirtyPhase::Committed),
            })
            || worker.is_some_and(|w| w.generation != dirty.worker_generation)
        {
            return Err(PreparedServingError::SupersededBuild);
        }
        let base = old.local().unwrap();
        if Arc::strong_count(old) != 1
            || !matches!(&old.0, SnapshotData::Local(s) if Arc::strong_count(s)==1)
            || Arc::strong_count(&base.window) != 1
            || Arc::strong_count(&base.window.payload) != 1
        {
            return Err(PreparedServingError::LiveGenerationOverlap);
        }
        check_prepared_rebuild_cancellation(self.cancellation)?;
        let mut checkpoint = self
            .registry
            .allocations
            .take_exclusive_local(&mut slot, &mut dirty)?;
        drop(std::mem::take(&mut checkpoint.lifetime));
        let (window, resized) = PreparedWindowIndex::retire_discovery(checkpoint.window, discard);
        checkpoint.window = window;
        checkpoint.resident_estimated_bytes = PreparedLocalSnapshot::estimate(
            &checkpoint.window,
            checkpoint.fts.as_deref(),
            &checkpoint.ranking,
            checkpoint.resident.as_ref(),
        );
        let next = Arc::new(PreparedServingSnapshot::local_snapshot(checkpoint));
        // The exclusive replacement only released allocations. Keep its retry metadata installed
        // even if sizing reports an error, with admission closed and all receipts outstanding.
        let tracked = self.registry.allocations.reserve(&next, None, &[], true);
        dirty.live_snapshots.push(Arc::downgrade(&next));
        advance_revision(&mut dirty.publication_id);
        *slot = Some(next.clone());
        self.registry
            .directory_repair_pending
            .store(true, Ordering::Release);
        self.registry.notify_admission_changed(&dirty);
        resized?;
        tracked?;
        Ok(next)
    }

    fn refresh_once<S: crate::ProductStorageAccess>(
        &self,
        access: &S,
        action: LocalRefresh<'_>,
        worker: Option<WorkerBuild<'_>>,
        owned_base: Option<Arc<PreparedServingSnapshot>>,
        resume: Option<&TermId>,
    ) -> Result<RefreshStep, PreparedServingError> {
        let expected = owned_base.as_ref();
        let registry = self.registry;
        let rebuild = registry.local_rebuild();
        let base = expected.and_then(|s| s.local());
        let now = self.runtime.now();
        let calendar = RutgersTermWindow::at(now, RutgersTermWindowScope::Local)?;
        let resident_term = base
            .and_then(|s| s.resident.as_ref().map(|r| &r.term))
            .or(resume);
        let dirty = registry.dirty_state()?;
        if let LocalRefresh::QueryDirectory(keys, read) = action
            && let Some(current) = expected
            && !dirty.directory_closed
            && (dirty.worker.is_some()
                || !keys.iter().all(|k| {
                    calendar
                        .visible_terms()
                        .iter()
                        .any(|e| e.term() == k.term())
                })
                || (resume.is_none()
                    && !dirty.directory_closed
                    && !current
                        .local()
                        .is_some_and(|s| s.window.rebuilding_discovery)
                    && !dirty.query_recovery_needed(current, keys, read)))
        {
            return Ok(RefreshStep::Published(current.clone()));
        }
        let revision = dirty.commit_revision;
        let ranking = dirty.ranking_revision;
        let retired = dirty.retired_estimate.clone();
        let staged = dirty.staged_revision == Some(revision)
            && base.is_some_and(|s| calendar.current_term() == &s.window.current_term);
        let verified_resume = resume.is_some() && dirty.resume_verified_revision == Some(revision);
        let active =
            active_term(&dirty, expected.map(Arc::as_ref), calendar.current_term()).clone();
        let flight = dirty
            .flights
            .front()
            .filter(|f| matches!(f.phase, FlightPhase::Building))
            .map(|f| f.term.clone());
        let executed = worker.and_then(|w| w.full_epochs);
        let scopes = executed.map(|ids| {
            ids.iter()
                .filter_map(|id| dirty.full_epochs.get(id).map(|t| &t.scope))
                .collect::<Vec<_>>()
        });
        let mut affected = match action {
            LocalRefresh::Full => scopes.as_ref().and_then(|scopes| {
                scopes
                    .iter()
                    .map(|s| match s {
                        CatalogScope::Target(k) | CatalogScope::HeavyTarget(k) => Some(k.clone()),
                        _ => None,
                    })
                    .collect::<Option<BTreeSet<_>>>()
            }),
            LocalRefresh::Open(keys, _) | LocalRefresh::QueryDirectory(keys, _) => {
                Some(keys.iter().cloned().collect())
            }
        };
        let restore = resident_term.filter(|term| action.requires_resident(term, &dirty, worker));
        let finish_resume = resume.is_some() && (restore.is_some() || !dirty.resume_required);
        let recoveries = dirty.recoveries(worker.is_some(), |scope| match action {
            LocalRefresh::Full => true,
            LocalRefresh::QueryDirectory(keys, read) => match scope {
                CatalogScope::Target(k) | CatalogScope::HeavyTarget(k) => keys.contains(k),
                CatalogScope::Fts => matches!(
                    read,
                    PreparedRead::KeywordSearch | PreparedRead::KeywordDictionary
                ),
                CatalogScope::Discovery => false,
            },
            LocalRefresh::Open(keys, _) => {
                matches!(scope, CatalogScope::Target(k) | CatalogScope::HeavyTarget(k) if keys.contains(k))
            }
        });
        let worker_free = worker.is_none() && dirty.worker.is_none();
        let known_failed: BTreeSet<_> = base
            .into_iter()
            .flat_map(|s| s.window.heavy_failures.keys().cloned())
            .collect();
        let recover_ranking = (matches!(action, LocalRefresh::Full)
            && registry
                .allocations
                .ranking_rejection
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some())
            || base.is_some_and(|s| {
                s.window.fts_failed
                    || s.window.incomplete_ranking
                    || !s.window.fts_failed_targets.is_empty()
                    || s.ranking.needs_verification
                    || (s.fts.is_none() && s.ranking.signatures.is_some())
            })
            || recoveries.iter().any(|id| {
                dirty
                    .full_epochs
                    .get(id)
                    .is_some_and(|t| t.scope == CatalogScope::Fts)
            });
        if let Some(keys) = &mut affected {
            keys.extend(recoveries.iter().filter_map(
                |id| match &dirty.full_epochs.get(id)?.scope {
                    CatalogScope::Target(key) | CatalogScope::HeavyTarget(key) => Some(key.clone()),
                    _ => None,
                },
            ));
        }
        let open_revision = match action {
            LocalRefresh::Open(keys, _) => Some(OpenRevision::capture(&dirty, keys.iter())),
            _ => None,
        };
        let term_keys = resident_term.map(product_target_keys).unwrap_or_default();
        let full_open_revision = match action {
            LocalRefresh::Open(keys, _) => {
                Some(OpenRevision::capture(&dirty, keys.iter().chain(&term_keys)))
            }
            _ => None,
        };
        let scoped_catalog = matches!(action, LocalRefresh::Full) && affected.is_some();
        if let Some(keys) = &mut affected {
            keys.extend(term_keys.iter().cloned());
        }
        let ranking_health = dirty.fts_revision;
        let all_keys: BTreeSet<_> = calendar
            .visible_terms()
            .iter()
            .flat_map(|e| product_target_keys(e.term()))
            .chain(affected.iter().flat_map(|v| v.iter().cloned()))
            .chain(term_keys.iter().cloned())
            .collect();
        let observed = scoped_catalog.then(|| OpenRevision::capture(&dirty, all_keys.iter()));
        let metadata_due = dirty.refresh_open_metadata.clone();
        let mut ranking_overflow = None;
        let mut proof = ComponentVerification::default();
        drop(dirty);
        let built = with_reader(access, |storage| {
            let mut verify_resident_open = false;
            if let LocalRefresh::Open(keys, _) = action
                && let Some(base) = base
                && calendar.current_term() == &base.window.current_term
                && !base.window.rebuilding_discovery
                && !staged
                && (resume.is_none() || restore.is_none())
            {
                match self.update_open_targets(
                    storage,
                    base,
                    keys,
                    &active,
                    flight.as_ref(),
                    &metadata_due,
                )? {
                    OpenUpdate::Inactive => return Ok(None),
                    OpenUpdate::Overlay(snapshot) => {
                        return Ok(Some(RefreshResult {
                            retry_directory: false,
                            snapshot,
                            built: false,
                            rejection: None,
                            defer: None,
                            full_directory: false,
                        }));
                    }
                    OpenUpdate::Directory => {}
                    OpenUpdate::Term => verify_resident_open = true,
                }
            }
            let mut checked = BTreeMap::new();
            if let Some(old) = base.filter(|s| {
                !matches!(action, LocalRefresh::QueryDirectory(..))
                    && s.resident.is_none()
                    && s.ranking.revision == ranking
            }) {
                let probe_keys = old
                    .window
                    .heavy_failures
                    .iter()
                    .filter(|(k, failure)| {
                        resident_term != Some(k.term())
                            && ((worker_free && matches!(action, LocalRefresh::Full))
                                || (failure.probe_pending
                                    || old.window.failure_source_changed(k, failure)))
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                checked = self.probe_masked(storage, old, &probe_keys, &mut proof)?;
            }
            let reuse_staged = staged
                && checked.is_empty()
                && base.is_some_and(|old| {
                    matches!(action, LocalRefresh::QueryDirectory(..))
                        || old.window.heavy_failures.iter().all(|(k, failure)| {
                            !(worker_free && matches!(action, LocalRefresh::Full))
                                && !failure.probe_pending
                                && !old.window.failure_source_changed(k, failure)
                        })
                });
            let (window, verify_keys) = if reuse_staged {
                (base.unwrap().window.clone(), BTreeSet::new())
            } else {
                let reservation = DirectoryReservation::new(registry, base, true);
                let mut window = PreparedWindowIndex::read_reserved(
                    storage,
                    now,
                    base.map(|s| s.window.as_ref()),
                    self.isolate,
                    self.cancellation,
                    affected.as_ref(),
                    Some(&known_failed),
                    &reservation,
                )?;
                let verify_keys: BTreeSet<_> = base
                    .into_iter()
                    .flat_map(|s| s.window.heavy_failures.iter())
                    .filter(|(key, failure)| {
                        !matches!(action, LocalRefresh::QueryDirectory(..))
                            && window.is_ready(key)
                            && ((worker_free && matches!(action, LocalRefresh::Full))
                                || (failure.probe_pending
                                    || window.failure_source_changed(key, failure)))
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                if let Some(old) = base {
                    window.retain_heavy_failures(&old.window, Some(&verify_keys));
                }
                if let Some(old) = base
                    && checked.keys().any(|key| {
                        old.window.source.targets.get(key) != window.source.targets.get(key)
                            || old.window.open.get(key) != window.open.get(key)
                    })
                {
                    return Err(PreparedServingError::PublicationChanged);
                }
                for (key, failure) in &checked {
                    if proof.deferred_probes.contains(key) {
                        continue;
                    }
                    if !proof.catalogs.contains(key) && failure.catalog.is_some() {
                        window.record_heavy_failure(key, HeavyComponent::Catalog);
                    }
                    if !proof.overlays.contains(key) && failure.open.is_some() {
                        window.record_heavy_failure(key, HeavyComponent::Open);
                    }
                }
                window.finish()?;
                (window.share(base.map(|s| &s.window)), verify_keys)
            };
            let mut local =
                PreparedLocalSnapshot::from_parts(window, None, LocalRanking::default(), None)?;
            let ranking_result = if let Some(old) = base.filter(|s| s.fts.is_some()) {
                self.update_ranking(
                    storage,
                    &mut local,
                    old,
                    ranking,
                    (matches!(action, LocalRefresh::Full) && !verified_resume) || recover_ranking,
                )
            } else if recover_ranking {
                local
                    .refresh_fts(
                        storage,
                        base,
                        ranking,
                        self.isolate,
                        self.cancellation,
                        registry,
                    )
                    .map(Some)
            } else {
                Ok(None)
            };
            if matches!(
                ranking_result,
                Err(PreparedServingError::RankingDirectoryRequired)
            ) {
                return RefreshResult::stage_for_ranking(&local, resident_term);
            }
            let mut verification = registry.allocations.directory_after_ranking(
                ranking_result,
                &local.window,
                ranking,
                &mut ranking_overflow,
            )?;
            // Reuse the early masked probe only if its lower bound still proves this
            // newly-read directory cannot fit. Otherwise verify against the new sources here.
            if !proof.probe_capacity.is_empty() {
                let dirty = registry.dirty_state()?;
                let dir_bytes = local.without_term()?.resident_estimated_bytes;
                proof.probe_capacity.retain(|term, probe| {
                    let fresh = CapacityStamp::capture(&dirty, &local, term);
                    let bytes = probe
                        .bytes
                        .saturating_sub(probe.directory_bytes)
                        .saturating_add(dir_bytes);
                    let reuse = probe.stamp.same_sources(&fresh)
                        && bytes > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET;
                    if reuse {
                        probe.bytes = bytes;
                        probe.directory_bytes = dir_bytes;
                        probe.stamp = fresh;
                    } else {
                        checked.retain(|k, _| k.term() != term);
                        proof.deferred_probes.retain(|k| k.term() != term);
                    }
                    reuse
                });
            }
            let resident = base.and_then(|s| s.resident.as_ref());
            let term = resident
                .map(|r| &r.term)
                .or(restore)
                .filter(|t| local.window.source.targets.keys().any(|k| k.term() == *t));
            let dir_bytes = local.without_term()?.resident_estimated_bytes;
            {
                let dirty = registry.dirty_state()?;
                for k in &verify_keys {
                    if let Some(cached) =
                        dirty.capacity.get(k.term()).and_then(|r| r.probe.as_ref())
                        && let Some(probe) = cached.at_directory(
                            CapacityStamp::capture(&dirty, &local, k.term()),
                            dir_bytes,
                        )
                    {
                        proof.probe_capacity.insert(k.term().clone(), probe);
                        proof.deferred_probes.insert(k.clone());
                    }
                }
            }
            let probes: Vec<_> = verify_keys
                .iter()
                .filter(|k| {
                    term != Some(k.term())
                        && !checked.contains_key(*k)
                        && !proof.probe_capacity.contains_key(k.term())
                })
                .cloned()
                .collect();
            let needs_cold_index = !matches!(action, LocalRefresh::QueryDirectory(..))
                && (!probes.is_empty()
                    || term.is_some_and(|_| {
                        verify_resident_open
                            || resident
                                .is_none_or(|r| !local.same_resident_inputs(base.unwrap(), r))
                    }));
            if local.fts.is_none()
                && needs_cold_index
                && !recover_ranking
                && base.is_none_or(|s| s.fts.is_none())
            {
                let result = local
                    .refresh_fts(
                        storage,
                        base,
                        ranking,
                        self.isolate,
                        self.cancellation,
                        registry,
                    )
                    .map(Some);
                if matches!(result, Err(PreparedServingError::RankingDirectoryRequired)) {
                    return RefreshResult::stage_for_ranking(&local, resident_term);
                }
                verification = registry.allocations.directory_after_ranking(
                    result,
                    &local.window,
                    ranking,
                    &mut ranking_overflow,
                )?;
            }
            if ranking_overflow.is_some() {
                proof.deferred_probes.extend(verify_keys.iter().cloned());
            }
            if ranking_overflow.is_none() && !probes.is_empty() && resident.is_some() {
                proof.deferred_probes.extend(probes.iter().cloned());
                if let Some(v) = verification.take() {
                    v.finish(storage, &local, self.isolate, self.cancellation)?;
                    proof.ranking = true;
                }
                // A probe of another term participates in the same lease drain as a user selection.
                return Ok(Some(RefreshResult {
                    retry_directory: false,
                    snapshot: local.without_term()?,
                    built: false,
                    rejection: None,
                    defer: resident.map(|r| r.term.clone()),
                    full_directory: true,
                }));
            }
            if ranking_overflow.is_none() && !probes.is_empty() {
                for key in &probes {
                    let probe = match self.recovery_probe(storage, &local, base, key, &mut proof) {
                        Ok(Some(probe)) => probe,
                        Ok(None) => continue,
                        Err(PreparedServingError::TermDrainRequired) => {
                            proof.deferred_probes.insert(key.clone());
                            if let Some(v) = verification.take() {
                                v.finish(storage, &local, self.isolate, self.cancellation)?;
                                proof.ranking = true;
                            }
                            return Ok(Some(RefreshResult {
                                snapshot: local.without_term()?,
                                retry_directory: true,
                                built: false,
                                rejection: None,
                                defer: resume.cloned(),
                                full_directory: true,
                            }));
                        }
                        Err(error) => return Err(error),
                    };
                    local = probe.without_term()?;
                    drop(probe);
                }
            }
            if let Some(old) = base
                && !proof.deferred_probes.is_empty()
            {
                let w = Arc::make_mut(&mut local.window);
                for key in &proof.deferred_probes {
                    if let Some(failure) = old.window.heavy_failures.get(key) {
                        let mut retained = failure.clone();
                        retained.probe_pending = true;
                        let capacity_verified = proof.probe_capacity.contains_key(key.term())
                            || (ranking_overflow.is_some()
                                && old.directory_verified_capacity(key)
                                && old.window.source.targets.get(key) == w.source.targets.get(key)
                                && old.window.open.get(key) == w.open.get(key));
                        if capacity_verified
                            && !w.fts_failed
                            && !w.fts_failed_targets.contains(key)
                            && w.source.targets.get(key).is_some_and(|g| g.ready)
                            && (ranking_overflow.is_some()
                                || local.fts.as_ref().is_some_and(|f| f.healthy()))
                            && (!w.unavailable_targets.contains(key)
                                || w.capacity_targets.contains(key))
                        {
                            w.capacity_targets.insert(key.clone());
                        }
                        w.heavy_failures.insert(key.clone(), retained);
                        w.unavailable_targets.insert(key.clone());
                    }
                }
                w.finish()?;
            }
            if let Some(capacity) = ranking_overflow {
                proof.ranking = true;
                ranking_overflow = registry
                    .allocations
                    .retain_ranking_capacity(capacity, &local.window);
                // Directory/Open proofs survive a ranking-only capacity rejection.
                return Ok(Some(RefreshResult {
                    retry_directory: false,
                    built: false,
                    rejection: None,
                    defer: None,
                    full_directory: true,
                    snapshot: PreparedLocalSnapshot::from_parts(
                        local.window,
                        None,
                        LocalRanking::default(),
                        None,
                    )?,
                }));
            }
            if matches!(action, LocalRefresh::QueryDirectory(..)) {
                if let Some(v) = verification {
                    v.finish(storage, &local, self.isolate, self.cancellation)?;
                    proof.ranking = true;
                }
                if let (Some(old), Some(r)) = (base, resident)
                    && r.foundation.catalogs.keys().all(|k| {
                        local.resident_input_matches(old, k)
                            && local.window.open.get(k) == old.window.open.get(k)
                    })
                    && PreparedLocalSnapshot::estimate(
                        &local.window,
                        local.fts.as_deref(),
                        &local.ranking,
                        Some(r),
                    ) <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
                {
                    local = PreparedLocalSnapshot::from_parts(
                        local.window,
                        local.fts,
                        local.ranking,
                        Some(r.clone()),
                    )?;
                } else {
                    local = local.without_term()?;
                }
                return Ok(Some(RefreshResult {
                    retry_directory: false,
                    snapshot: local,
                    built: false,
                    rejection: None,
                    defer: None,
                    full_directory: true,
                }));
            }
            let mut built = false;
            let mut rejection = retired
                .as_ref()
                .filter(|_| resume.is_some())
                .and_then(|r| r.intrinsic_rejection(&local.without_term().ok()?));
            if rejection.is_some() {
                registry
                    .allocations
                    .budget_rejections
                    .fetch_add(1, Ordering::Relaxed);
            }
            let mut defer = None;
            if let Some(term) = term.filter(|_| rejection.is_none()) {
                let requires_build = verify_resident_open
                    || resident.is_none_or(|r| !local.same_resident_inputs(base.unwrap(), r));
                if requires_build {
                    let keys = product_target_keys(term);
                    let result = (|| {
                        registry.dirty_state()?.check_capacity(&local, term)?;
                        self.plan_republications(storage, &local, base, &keys)?;
                        registry.builds_started.fetch_add(1, Ordering::Relaxed);
                        let lease = resident
                            .map(|r| r.lease.clone())
                            .unwrap_or_else(|| Arc::new(TermLease(registry.allocations.clone())));
                        self.build_term(
                            storage,
                            local.without_term()?,
                            base,
                            BuildTargets::Term(&keys),
                            lease,
                            &mut proof,
                        )
                    })();
                    match result {
                        Ok(snapshot) => {
                            local = snapshot;
                            built = true;
                        }
                        Err(PreparedServingError::ResidentBudgetExceeded {
                            estimated_bytes,
                            ..
                        }) => {
                            registry
                                .allocations
                                .budget_rejections
                                .fetch_add(1, Ordering::Relaxed);
                            rejection = Some((term.clone(), estimated_bytes));
                        }
                        Err(PreparedServingError::TermDrainRequired) => {
                            defer = Some(term.clone());
                        }
                        Err(e) => return Err(e),
                    }
                } else if let Some(r) = resident {
                    local.resident = Some(r.clone());
                    let keys: Vec<_> = r
                        .open
                        .iter()
                        .filter(|(k, o)| {
                            local
                                .window
                                .open
                                .get(*k)
                                .and_then(WindowOpenState::active_stamp)
                                != Some((
                                    o.catalog_content_version,
                                    o.observation_sequence,
                                    o.attempt_sequence,
                                    o.last_failure_attempt_sequence,
                                ))
                                || matches!(action,LocalRefresh::Open(keys,_) if keys.contains(k))
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    if !keys.is_empty() {
                        match local.replace_overlays(
                            storage,
                            self.runtime,
                            self.open_runtime,
                            &keys,
                            base.unwrap(),
                        ) {
                            Ok(next) => local = next,
                            Err(PreparedServingError::TermDrainRequired) => {
                                local.resident = None;
                                defer = Some(term.clone());
                            }
                            Err(PreparedServingError::ResidentBudgetExceeded {
                                estimated_bytes,
                                ..
                            }) => {
                                local.resident = None;
                                rejection = Some((term.clone(), estimated_bytes));
                                registry
                                    .allocations
                                    .budget_rejections
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
            if let Some(v) = verification {
                v.finish(storage, &local, self.isolate, self.cancellation)?;
                proof.ranking = true;
            }
            let directory = local.without_term()?;
            let snapshot = match PreparedLocalSnapshot::from_parts(
                local.window,
                local.fts,
                local.ranking,
                local.resident,
            ) {
                Err(PreparedServingError::ResidentBudgetExceeded {
                    estimated_bytes, ..
                }) if term.is_some() => {
                    rejection = Some((term.unwrap().clone(), estimated_bytes));
                    registry
                        .allocations
                        .budget_rejections
                        .fetch_add(1, Ordering::Relaxed);
                    directory
                }
                result => result?,
            };
            Ok(Some(RefreshResult {
                retry_directory: false,
                snapshot,
                built,
                rejection,
                defer,
                full_directory: true,
            }))
        })?;
        drop(rebuild);
        check_prepared_rebuild_cancellation(self.cancellation)?;
        let open_epochs = match action {
            LocalRefresh::Full | LocalRefresh::QueryDirectory(..) => None,
            LocalRefresh::Open(_, epochs) => epochs,
        };
        if let Some(updated) = built {
            let global_revision = (matches!(
                action,
                LocalRefresh::Full | LocalRefresh::QueryDirectory(..)
            ) && !scoped_catalog)
                .then_some(revision);
            let dependencies = observed.as_ref().map(|original| {
                let mut scoped = original.clone();
                let w = &updated.snapshot.window;
                scoped.targets.retain(|key, _| {
                    affected.as_ref().is_some_and(|v| v.contains(key))
                        || term_keys.contains(key)
                        || known_failed.contains(key)
                        || base.is_none_or(|old| {
                            old.window.source.targets.get(key) != w.source.targets.get(key)
                                || old.window.is_ready(key) != w.is_ready(key)
                                || old.window.discovered_targets.contains(key)
                                    != w.discovered_targets.contains(key)
                        })
                });
                scoped
            });

            let scoped = if updated.full_directory {
                full_open_revision.as_ref()
            } else {
                open_revision.as_ref()
            };
            let controls = LocalInstall {
                built: updated.built,
                rejection: updated.rejection.as_ref().map(|(t, b)| (t, *b)),
                recoveries: updated.full_directory.then_some(&recoveries),
                defer_term: updated.defer.as_ref(),
                finish_resume: (finish_resume || ranking_overflow.is_some())
                    && updated.full_directory,
                needs_restore: restore.is_some(),
                verified_directory: updated.full_directory,
                open_revision: dependencies.as_ref().or(scoped),
                observed_catalog: observed.as_ref(),
                fts_health: scoped_catalog.then_some(ranking_health),
                proof: Some(&proof),
                ranking: ((scoped.is_some() || scoped_catalog) && updated.full_directory)
                    .then_some(ranking),
                open_epochs,
                retry_overlap: true,
                ..Default::default()
            };
            let resume = updated.defer.is_some() || updated.retry_directory;
            let (worker, controls) = if updated.retry_directory {
                (
                    worker.map(|w| WorkerBuild {
                        full_epochs: None,
                        ..w
                    }),
                    LocalInstall {
                        recoveries: None,
                        open_epochs: None,
                        ..controls
                    },
                )
            } else {
                (worker, controls)
            };
            let step = registry.publish_candidate(
                owned_base,
                updated.snapshot,
                global_revision,
                worker,
                controls,
            )?;
            if let Some(proof) = ranking_overflow
                && matches!(step, RefreshStep::Published(_))
            {
                ensure_prepared_resident_budget(proof.bytes)?;
            }
            if resume {
                Ok(RefreshStep::Resume)
            } else {
                Ok(step)
            }
        } else {
            let mut dirty = registry.dirty_state()?;
            let current = registry.snapshot_for_rebuild()?;
            let relevant = |term: &&TermId| matches!(action,LocalRefresh::Open(keys,_) if keys.iter().any(|k|k.term()==*term));
            if worker.is_some_and(|w| {
                w.generation != dirty.worker_generation || registry.closed.load(Ordering::Acquire)
            }) || open_revision.as_ref().is_none_or(|r| !r.matches(&dirty))
                || expected.is_none_or(|s| !Arc::ptr_eq(s, &current))
                || dirty
                    .flights
                    .front()
                    .filter(|f| matches!(f.phase, FlightPhase::Building))
                    .map(|f| &f.term)
                    .filter(relevant)
                    != flight.as_ref().filter(relevant)
            {
                return Err(PreparedServingError::SupersededBuild);
            }
            if let Some(epochs) = open_epochs {
                retire_open_epochs(&mut dirty, epochs, None);
                registry.notify_admission_changed(&dirty);
            }
            Ok(RefreshStep::Published(current))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared_serving::term_residency::fixture::*;
    use crate::{
        ExtensionRequest, FixedRefreshPolicyProvider, RequestMethod, RouteExtension,
        SharedProductRoutes,
    };
    use bcsp_contracts::{
        CatalogDiscoveryRequestV1, DynamicFilterValidationRequestV3, FilterRequestV1,
        FilterValuesInputV1, HttpRequestEnvelope,
    };

    type Clock = fn() -> time::OffsetDateTime;
    type Routes = SharedProductRoutes<Clock, FixedRefreshPolicyProvider>;

    struct Fixture {
        routes: Routes,
        runtime: SharedRuntimeContext<Clock, FixedRefreshPolicyProvider>,
        registry: Arc<PreparedServingRegistry>,
        directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new(terms: &[TermId], notes: usize) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let mut db = OperationalStorage::open(directory.path().join("calendar.db")).unwrap();
            if !terms.is_empty() {
                seed_full_window(&mut db, terms, notes);
            }
            let runtime = SharedRuntimeContext::new(
                bcsp_open::OpenCounterAudience::Public,
                fixture_now as Clock,
                FixedRefreshPolicyProvider::new(
                    RefreshPolicy::try_new(
                        Duration::from_secs(600),
                        bcsp_open::GeneralOpenInterval::public(),
                    )
                    .unwrap(),
                ),
            );
            let routes =
                SharedProductRoutes::new(Arc::new(Mutex::new(db)), runtime.clone(), Arc::default());
            let registry = routes.prepared_serving_registry();
            Self {
                routes,
                runtime,
                registry,
                directory,
            }
        }
        fn select(
            &self,
            term: &TermId,
            timeout: Duration,
        ) -> Result<PreparedServingBinding, PreparedServingError> {
            let keys = product_target_keys(term);
            let key = &keys[..1];
            loop {
                let directory =
                    self.registry
                        .snapshot_for(Some(key), PreparedRead::CatalogAndOpen, timeout)?;
                assert!(directory.is_ready(&key[0]));
                if let Some(binding) = self.registry.bind_requested(
                    &self.routes.storage(),
                    &self.runtime,
                    &self.routes.open_runtime(),
                    directory,
                    key,
                    PreparedRead::CatalogAndOpen,
                    timeout,
                )? {
                    return Ok(binding);
                }
            }
        }
        fn publish_fresh_directory(&self) -> Arc<PreparedServingSnapshot> {
            let old = self.registry.snapshot_for_rebuild().unwrap();
            let directory = build_prepared_serving_snapshot(
                &mut self.routes.storage().lock().unwrap(),
                &self.runtime,
                &self.routes.open_runtime(),
                ServiceRuntimeV1::Local,
            )
            .unwrap();
            self.registry
                .publish_if_unchanged(Some(&old), directory)
                .unwrap()
        }

        fn metrics(&self) -> PreparedResidencyMetrics {
            self.registry.residency_metrics().unwrap()
        }
        fn post(
            &self,
            path: &'static str,
            body: impl serde::Serialize,
        ) -> crate::ExtensionResponse {
            self.routes.handle(ExtensionRequest::new(
                RequestMethod::Post,
                path,
                None,
                serde_json::to_vec(&HttpRequestEnvelope::new(body)).unwrap(),
            ))
        }
    }

    fn until(mut condition: impl FnMut() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for residency transition"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn empty_and_multi_term_startup_serve_discovery_and_neutral_validation_without_a_load() {
        let terms = nine_target_terms();
        for selection in [&terms[..0], &terms[..]] {
            let f = Fixture::new(selection, 0);
            let directory = f.registry.snapshot().unwrap();
            assert!(directory.resident_term().is_none());
            assert!(directory.local().unwrap().fts.is_none());
            assert!(directory.fts_healthy());
            let discovery = f.post(
                crate::PRODUCT_CATALOG_DISCOVERY_PATH,
                CatalogDiscoveryRequestV1::new(),
            );
            assert_eq!(discovery.status(), 200);
            let response: bcsp_contracts::HttpSuccessEnvelope<CatalogDiscoveryResponseV1> =
                serde_json::from_slice(discovery.body()).unwrap();
            assert_eq!(
                response.data().core_code_dictionaries.len(),
                selection.len() * 3
            );
            assert_eq!(directory.discovery_at(fixture_now()), *response.data());
            for term in selection {
                let input = FilterValuesInputV1::for_term(term.clone());
                let request = DynamicFilterValidationRequestV3::new(FilterRequestV1::new(
                    NormalizedFilterValuesV1::try_new(input).unwrap(),
                ));
                let response = f.post(crate::PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH, request);
                assert_eq!(response.status(), 200);
                let body: bcsp_contracts::HttpSuccessEnvelope<
                    bcsp_contracts::DynamicFilterValidationResponseV3,
                > = serde_json::from_slice(response.body()).unwrap();
                assert!(body.data().invalid_values.is_empty());
                let keys: Vec<_> = body
                    .data()
                    .target_versions
                    .iter()
                    .map(|v| {
                        assert_eq!(v.content_version.get(), 1);
                        v.target.clone()
                    })
                    .collect();
                let mut expected = product_target_keys(term);
                expected.sort();
                assert_eq!(keys, expected);
            }
            assert_eq!(
                (
                    f.metrics().term_builds_started,
                    f.metrics().term_builds_published
                ),
                (0, 0)
            );
        }
    }

    #[test]
    fn worker_free_switch_drains_raw_and_older_overlay_pins_and_reuses_the_sealed_index() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        FTS_SCAN_PASSES.set((0, 0, 0));
        let binding = f.select(&terms[0], Duration::ZERO).unwrap();
        let old = binding.generation().clone();
        let fts = old.local().unwrap().fts.clone().unwrap();
        assert!(Arc::ptr_eq(
            &old,
            f.select(&terms[0], Duration::ZERO).unwrap().generation()
        ));
        drop(binding);
        let target = product_target_keys(&terms[0]).remove(0);
        let replacement = rebuild_prepared_open_from_access(
            &f.routes.storage(),
            &f.runtime,
            &f.routes.open_runtime(),
            &[target],
            &f.registry,
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            &old.local().unwrap().resident.as_ref().unwrap().lease,
            &replacement
                .local()
                .unwrap()
                .resident
                .as_ref()
                .unwrap()
                .lease
        ));
        drop(replacement);
        assert_eq!(FTS_SCAN_PASSES.replace((0, 0, 0)), (1, 1, 1));
        assert!(matches!(
            f.select(&terms[1], Duration::from_millis(20)),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert_eq!(f.metrics().term_builds_started, 1);
        assert!(f.registry.snapshot().unwrap().resident_term().is_none());
        drop(old);
        let other = f.select(&terms[1], Duration::ZERO).unwrap();
        assert_eq!(other.resident_term(), Some(&terms[1]));
        assert!(Arc::ptr_eq(
            &fts,
            other.local().unwrap().fts.as_ref().unwrap()
        ));
        assert_eq!(FTS_SCAN_PASSES.get(), (0, 0, 0));
        assert_eq!(
            (
                f.metrics().term_builds_started,
                f.metrics().term_builds_published
            ),
            (2, 2)
        );
    }

    #[test]
    fn six_waiters_share_one_foreground_build_across_an_unrelated_open_commit() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let storage = f.routes.storage();
        let hold = storage.lock().unwrap();
        let (demand, mut finish) = super::super::tests::controlled_publications(&f.registry);
        std::thread::scope(|scope| {
            let threads = (0..6)
                .map(|_| {
                    scope.spawn(|| {
                        let b = f.select(&terms[0], Duration::ZERO).unwrap();
                        Arc::as_ptr(b.generation()) as usize
                    })
                })
                .collect::<Vec<_>>();
            until(|| {
                f.registry
                    .dirty_state()
                    .unwrap()
                    .flights
                    .front()
                    .is_some_and(|f| f.waiters == 6)
                    && f.metrics().term_builds_started == 1
            });
            let key = product_target_keys(&terms[1]).remove(0);
            demand
                .begin_open_publication(key)
                .unwrap()
                .commit_without_readiness_change();
            drop(hold);
            let generations: BTreeSet<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            assert_eq!(generations.len(), 1);
        });
        finish();
        assert_eq!(
            (
                f.metrics().term_builds_started,
                f.metrics().term_builds_published
            ),
            (1, 1)
        );
    }

    #[test]
    fn fifo_cohorts_claim_each_published_term_before_the_next_eviction() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let pin = f
            .select(&terms[0], Duration::ZERO)
            .unwrap()
            .generation()
            .clone();
        std::thread::scope(|scope| {
            let mut threads = Vec::new();
            for (i, term) in [&terms[1], &terms[2], &terms[1], &terms[0]]
                .into_iter()
                .enumerate()
            {
                let f = &f;
                threads.push(scope.spawn(move || {
                    let binding = f.select(term, Duration::from_secs(10)).unwrap();
                    assert_eq!(binding.resident_term(), Some(term));
                    f.metrics().term_builds_published
                }));
                until(|| f.registry.dirty_state().unwrap().flights.len() == i + 1);
            }
            assert_eq!(f.metrics().term_builds_started, 1);
            drop(pin);
            let builds: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            assert_eq!(builds, [2, 3, 4, 5]);
        });
        assert_eq!(f.metrics().budget_rejections, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_and_catalog_receipts_refresh_the_directory_and_only_build_the_selected_term() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let storage = f.routes.storage();
        let current = TermCampusKey::try_new("92026", "NB").unwrap();
        let unloaded = TermCampusKey::try_new("02027", "NK").unwrap();
        let policy = FixedRefreshPolicyProvider::new(f.runtime.refresh_policy().unwrap());
        let worker = PreparedServingRebuildRuntime::spawn_with_clock(
            storage.clone(),
            policy,
            f.runtime.counter_audience(),
            f.routes.open_runtime(),
            f.registry.clone(),
            fixture_now,
        );
        let demand = worker.demand();
        let before = f.registry.snapshot().unwrap().generation().clone();
        let ticket = demand.begin_open_publication(current.clone()).unwrap();
        record_target_open_failure(&mut storage.lock().unwrap(), &current);
        ticket.commit_without_readiness_change();
        let new = f.registry.snapshot_within(Duration::from_secs(5)).unwrap();
        assert!(!Arc::ptr_eq(&before, new.generation()));
        assert!(new.resident_term().is_none());
        assert!(new.local().unwrap().window.open[&current].failure.is_some());
        drop(new);
        let binding = f.select(&terms[0], Duration::ZERO).unwrap();
        let foundation = &binding
            .local()
            .unwrap()
            .resident
            .as_ref()
            .unwrap()
            .foundation;
        let ticket = demand.begin_target_publication(unloaded.clone()).unwrap();
        publish_target_catalog(&mut storage.lock().unwrap(), &unloaded, 0);
        ticket.commit();
        let new = f.registry.snapshot_within(Duration::from_secs(5)).unwrap();
        assert!(!new.is_ready(&unloaded));
        assert!(Arc::ptr_eq(
            foundation,
            &new.local().unwrap().resident.as_ref().unwrap().foundation
        ));
        drop(new);
        let ticket = demand.begin_open_publication(unloaded.clone()).unwrap();
        publish_target_open_lkg(&mut storage.lock().unwrap(), &unloaded);
        ticket.commit();
        let new = f.registry.snapshot_within(Duration::from_secs(5)).unwrap();
        assert!(new.is_ready(&unloaded) && !new.is_resident(&unloaded));
        let ticket = demand.begin_target_publication(unloaded.clone()).unwrap();
        record_target_open_failure(&mut storage.lock().unwrap(), &unloaded);
        ticket.commit_as_open(unloaded);
        let same = f.registry.snapshot_within(Duration::from_secs(5)).unwrap();
        assert!(Arc::ptr_eq(new.generation(), same.generation()));
        assert_eq!(
            (
                f.metrics().term_builds_started,
                f.metrics().term_builds_published
            ),
            (1, 1)
        );
        worker.shutdown().await;
    }

    #[test]
    fn invalid_unready_and_empty_implicit_scopes_leave_the_resident_term_admitted() {
        use bcsp_contracts::{CourseQueryRequestV1, CourseSortV1, PageRequestV1};
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let storage = f.routes.storage();
        let mut offered = window_targets(&terms[..1]);
        offered.push(TermCampusKey::try_new("02027", "NK").unwrap());
        publish_selector_discovery(&mut storage.lock().unwrap(), &terms[..2], &offered);
        f.routes.rebuild_prepared_serving_snapshot().unwrap();
        let pin = f.select(&terms[0], Duration::ZERO).unwrap();
        for (term, campus, status, code) in [
            (&terms[1], Some("NB"), 400, "INVALID_FILTER"),
            (&terms[1], Some("NK"), 503, "SEARCH_DATA_NOT_READY"),
            (&terms[2], None, 503, "CATALOG_NOT_READY"),
        ] {
            let mut input = FilterValuesInputV1::for_term(term.clone());
            input.campuses = campus
                .into_iter()
                .map(|code| code.try_into().unwrap())
                .collect();
            let response = f.post(
                crate::PRODUCT_COURSE_SEARCH_PATH,
                CourseQueryRequestV1 {
                    filters: FilterRequestV1::new(
                        NormalizedFilterValuesV1::try_new(input).unwrap(),
                    ),
                    page: PageRequestV1::default(),
                    sort: CourseSortV1::default(),
                },
            );
            assert_eq!(response.status(), status);
            assert!(String::from_utf8_lossy(response.body()).contains(code));
            assert!(Arc::ptr_eq(
                pin.generation(),
                f.registry.snapshot().unwrap().generation()
            ));
        }
        assert_eq!(f.metrics().term_builds_started, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn first_open_for_a_selected_term_rebuilds_its_membership_before_admission() {
        let f = Fixture::new(&[], 0);
        let storage = f.routes.storage();
        let term = TermId::try_from("92026").unwrap();
        let keys = product_target_keys(&term);
        {
            let mut db = storage.lock().unwrap();
            publish_selector_discovery(&mut db, std::slice::from_ref(&term), &keys);
            for key in &keys[..2] {
                publish_target_catalog(&mut db, key, 0);
            }
            publish_target_open_lkg(&mut db, &keys[0]);
        }
        f.routes.rebuild_prepared_serving_snapshot().unwrap();
        let old = f.select(&term, Duration::ZERO).unwrap();
        assert!(!old.is_ready(&keys[1]));
        let worker = PreparedServingRebuildRuntime::spawn_with_clock(
            storage.clone(),
            FixedRefreshPolicyProvider::new(f.runtime.refresh_policy().unwrap()),
            f.runtime.counter_audience(),
            f.routes.open_runtime(),
            f.registry.clone(),
            fixture_now,
        );
        {
            let _hold = f.registry.rebuild_guard().unwrap();
            let ticket = worker
                .demand()
                .begin_open_publication(keys[1].clone())
                .unwrap();
            publish_target_open_lkg(&mut storage.lock().unwrap(), &keys[1]);
            ticket.commit();
            let unaffected = f.select(&term, Duration::ZERO).unwrap();
            assert!(Arc::ptr_eq(unaffected.generation(), old.generation()));
        }

        let new = f.registry.snapshot_within(Duration::from_secs(5)).unwrap();
        assert!(new.is_ready(&keys[1]) && new.is_resident(&keys[1]));
        let previous = old.local().unwrap().resident.as_ref().unwrap();
        let next = new.local().unwrap().resident.as_ref().unwrap();
        assert!(Arc::ptr_eq(&previous.lease, &next.lease));
        assert!(Arc::ptr_eq(
            &previous.foundation.catalogs[&keys[0]].catalog,
            &next.foundation.catalogs[&keys[0]].catalog
        ));
        assert!(Arc::ptr_eq(
            &previous.foundation.catalogs[&keys[0]].dictionary,
            &next.foundation.catalogs[&keys[0]].dictionary
        ));
        assert!(f.select(&term, Duration::ZERO).is_ok());
        assert_eq!(
            (
                f.metrics().term_builds_started,
                f.metrics().term_builds_published
            ),
            (2, 2)
        );
        worker.shutdown().await;
    }

    #[test]
    fn open_replacement_retries_after_an_older_directory_pin_releases_its_budget() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let base = f
            .select(&terms[0], Duration::ZERO)
            .unwrap()
            .generation()
            .clone();
        let original = base.local().unwrap();
        let next = PreparedServingSnapshot::local_snapshot(original.clone());
        let mut padded = original.without_term().unwrap();
        // Reserve exactly the remaining estimate in a distinct directory allocation.
        Arc::make_mut(&mut padded.window);
        let small = PreparedServingSnapshot::local_snapshot(padded.clone());
        let remaining = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
            - live_resident_peak([base.as_ref(), &next, &small].into_iter());
        drop(small);
        Arc::make_mut(&mut padded.window).bytes += remaining;
        padded.resident_estimated_bytes += remaining;
        let pin = f
            .registry
            .publish_if_unchanged(Some(&base), PreparedServingSnapshot::local_snapshot(padded))
            .unwrap();
        let active = f.registry.publish_if_unchanged(Some(&pin), next).unwrap();
        let target = product_target_keys(&terms[0]).remove(0);
        let storage = f.routes.storage();
        record_target_open_failure(&mut storage.lock().unwrap(), &target);
        PROJECTED_OVERLAYS.set(0);
        assert!(matches!(
            rebuild_prepared_open_overlay(
                &mut storage.lock().unwrap(),
                &f.runtime,
                &f.routes.open_runtime(),
                &active,
                std::slice::from_ref(&target)
            ),
            Err(PreparedServingError::LiveGenerationOverlap)
        ));
        assert_eq!(
            PROJECTED_OVERLAYS.get(),
            0,
            "the excess was detected before Open projection"
        );
        let attempts = AtomicU64::new(0);
        let runtime = SharedRuntimeContext::new(f.runtime.counter_audience(), fixture_now, || {
            attempts.fetch_add(1, Ordering::Relaxed);
            Ok(f.runtime.refresh_policy().unwrap())
        });
        std::thread::scope(|scope| {
            let task = scope.spawn(|| {
                rebuild_prepared_open_from_access(
                    &storage,
                    &runtime,
                    &f.routes.open_runtime(),
                    std::slice::from_ref(&target),
                    &f.registry,
                )
            });
            until(|| attempts.load(Ordering::Relaxed) > 0);
            // The older directory exhausted the pre-allocation reservation.
            until(|| f.registry.allocations.writer.try_lock().is_ok());
            assert!(Arc::ptr_eq(
                &active,
                &f.registry.snapshot_for_rebuild().unwrap()
            ));
            drop(pin);
            let updated = task.join().unwrap().unwrap();
            assert!(
                updated
                    .overlay(&target)
                    .unwrap()
                    .last_failure_attempt_sequence
                    .is_some()
            );
            assert!(Arc::ptr_eq(
                &active
                    .local()
                    .unwrap()
                    .resident
                    .as_ref()
                    .unwrap()
                    .foundation,
                &updated
                    .local()
                    .unwrap()
                    .resident
                    .as_ref()
                    .unwrap()
                    .foundation
            ));
        });
        assert!(attempts.load(Ordering::Relaxed) >= 2);
        assert_eq!(f.metrics().budget_rejections, 0);
        assert_eq!(f.metrics().term_builds_started, 1);
    }

    #[test]
    fn a_panicking_foreground_builder_releases_its_flight_and_writer_reservation() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let failing = SharedRuntimeContext::new(
            f.runtime.counter_audience(),
            fixture_now,
            || -> Result<RefreshPolicy, crate::RefreshPolicyReadError> {
                panic!("injected projection failure")
            },
        );
        let keys = product_target_keys(&terms[0]);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = f.registry.bind_requested(
                &f.routes.storage(),
                &failing,
                &f.routes.open_runtime(),
                f.registry.snapshot().unwrap(),
                &keys,
                PreparedRead::Catalog,
                Duration::ZERO,
            );
        }));
        assert!(result.is_err());
        assert!(f.registry.dirty_state().unwrap().flights.is_empty());
        let next = f.select(&terms[1], Duration::ZERO).unwrap();
        assert_eq!(next.resident_term(), Some(&terms[1]));
        assert_eq!(
            (
                f.metrics().term_builds_started,
                f.metrics().term_builds_published
            ),
            (2, 1)
        );
    }

    #[test]
    fn local_publication_checks_live_union_before_swap_or_acknowledgement() {
        let f = Fixture::new(&[], 0);
        let old = f.registry.snapshot().unwrap().generation().clone();
        let make = |bytes| {
            let mut local = old.local().unwrap().clone();
            Arc::make_mut(&mut local.window).bytes = bytes;
            PreparedServingSnapshot::local_snapshot(
                PreparedLocalSnapshot::from_parts(
                    local.window,
                    None,
                    LocalRanking::default(),
                    None,
                )
                .unwrap(),
            )
        };
        let pin = f
            .registry
            .publish_if_unchanged(Some(&old), make(300 << 20))
            .unwrap();
        let current = f
            .registry
            .publish_if_unchanged(Some(&pin), make(1 << 20))
            .unwrap();
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        demand.begin_publication().unwrap().commit();
        let dirty = f.registry.dirty_state().unwrap();
        let ids = dirty.full_epochs.keys().copied().collect();
        let generation = dirty.worker_generation;
        drop(dirty);
        let peak = f.metrics().peak_estimated_bytes;
        let publish = || {
            f.registry.publish_checked(
                Some(&current),
                make(220 << 20),
                None,
                Some(WorkerBuild {
                    generation,
                    full_epochs: Some(&ids),
                }),
            )
        };
        assert!(matches!(
            publish(),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        assert!(Arc::ptr_eq(
            &current,
            &f.registry.snapshot_for_rebuild().unwrap()
        ));
        assert_eq!(f.registry.dirty_state().unwrap().full_epochs.len(), 1);
        assert!(
            f.metrics().peak_estimated_bytes > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
                && f.metrics().peak_estimated_bytes > peak
        );
        assert_eq!(f.metrics().budget_rejections, 1);
        drop(pin);
        publish().unwrap();
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
    }

    fn full_worker_pass<P: RefreshPolicyProvider>(
        f: &Fixture,
        runtime: &SharedRuntimeContext<Clock, P>,
    ) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError> {
        let dirty = f.registry.dirty_state()?;
        let ids = dirty
            .full_epochs
            .iter()
            .filter(|(_, t)| t.phase == DirtyPhase::Committed)
            .map(|(id, _)| *id)
            .collect();
        let generation = dirty.worker_generation;
        drop(dirty);
        LocalBuilder {
            registry: &f.registry,
            runtime,
            open_runtime: &f.routes.open_runtime(),
            cancellation: None,
            isolate: true,
        }
        .refresh(
            &f.routes.storage(),
            LocalRefresh::Full,
            Some(WorkerBuild {
                generation,
                full_epochs: Some(&ids),
            }),
        )
    }

    #[test]
    fn failed_global_catalog_rebuild_cannot_acknowledge_the_unchanged_selector() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let target = product_target_keys(&term).remove(0);
        let old = f.select(&term, Duration::ZERO).unwrap();
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let ticket = demand.begin_publication().unwrap();
        let storage = f.routes.storage();
        publish_target_catalog(&mut storage.lock().unwrap(), &target, 23);
        publish_target_open_lkg(&mut storage.lock().unwrap(), &target);
        ticket.commit();
        let broken =
            SharedRuntimeContext::new(f.runtime.counter_audience(), fixture_now as Clock, || {
                Err(crate::RefreshPolicyReadError)
            });
        assert!(full_worker_pass(&f, &broken).is_err());
        let dirty = f.registry.dirty_state().unwrap();
        let epochs = dirty.full_epochs.keys().copied().collect();
        let generation = dirty.worker_generation;
        drop(dirty);
        let cleared = clear_unchanged_full_tickets(
            &storage,
            &f.registry,
            &epochs,
            fixture_now(),
            generation,
            &PreparedRebuildCancellation::default(),
        )
        .unwrap();
        assert!(cleared.is_empty());
        assert!(matches!(
            f.registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert_eq!(old.entry(&target).unwrap().catalog.content_version.get(), 1);
        drop(old);
        let repaired = full_worker_pass(&f, &f.runtime).unwrap();
        assert_eq!(
            repaired
                .entry(&target)
                .unwrap()
                .catalog
                .content_version
                .get(),
            2
        );
        assert!(f.registry.snapshot().is_ok());
    }

    #[test]
    fn large_same_term_republication_drains_before_starting_a_heavy_allocation() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), CAPACITY_NOTE_BYTES);
        let old = f
            .select(&term, Duration::ZERO)
            .unwrap()
            .generation()
            .clone();
        assert!(old.foundation_bytes() > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET / 2);
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let ticket = demand.begin_publication().unwrap();
        let storage = f.routes.storage();
        for key in product_target_keys(&term) {
            publish_target_catalog(&mut storage.lock().unwrap(), &key, CAPACITY_NOTE_BYTES);
        }
        ticket.commit();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| full_worker_pass(&f, &f.runtime));
            until(|| {
                f.registry
                    .snapshot_for_rebuild()
                    .unwrap()
                    .resident_term()
                    .is_none()
            });
            assert_eq!(f.metrics().term_builds_started, 1);
            assert!(f.registry.snapshot().is_err());
            drop(old);
            let new = worker.join().unwrap().unwrap();
            assert_eq!(new.resident_term(), Some(&term));
        });
        let m = f.metrics();
        assert_eq!(
            (
                m.term_builds_started,
                m.term_builds_published,
                m.budget_rejections
            ),
            (2, 2, 0)
        );
        assert!(m.peak_estimated_bytes < PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    #[test]
    fn unpublished_open_candidates_hold_live_budget_and_publish_without_double_counting() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let base = f
            .select(&term, Duration::ZERO)
            .unwrap()
            .generation()
            .clone();
        let key = product_target_keys(&term).remove(0);
        let storage = f.routes.storage();
        let build = || {
            rebuild_prepared_open_overlay(
                &mut storage.lock().unwrap(),
                &f.runtime,
                &f.routes.open_runtime(),
                &base,
                std::slice::from_ref(&key),
            )
            .unwrap()
        };
        let first = build();
        let second = build();
        let live = live_resident_peak([base.as_ref(), &first, &second].into_iter());
        assert_eq!(f.registry.allocations.retained().bytes, live);
        assert!(f.metrics().peak_estimated_bytes >= live);
        let directory = base.local().unwrap().without_term().unwrap();
        let mut extra = directory.clone();
        Arc::make_mut(&mut extra.window);
        let sample = PreparedServingSnapshot::local_snapshot(extra.clone());
        let room = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
            - live_resident_peak([base.as_ref(), &first, &sample].into_iter());
        drop(sample);
        Arc::make_mut(&mut extra.window).bytes += room;
        extra.resident_estimated_bytes += room;
        let padded = || PreparedServingSnapshot::local_snapshot(extra.clone());
        assert!(matches!(
            f.registry.publish_if_unchanged(Some(&base), padded()),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        let next = f.registry.publish_if_unchanged(Some(&base), first).unwrap();
        assert_eq!(f.registry.allocations.retained().bytes, live);
        drop(second);
        f.registry
            .publish_if_unchanged(Some(&next), padded())
            .unwrap();
        assert!(f.metrics().peak_estimated_bytes > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    fn pad_resident(f: &Fixture, term: &TermId, headroom: u64) {
        let binding = f.select(term, Duration::ZERO).unwrap();
        let mut local = binding.local().unwrap().clone();
        let resident = local.resident.as_mut().unwrap();
        let extra =
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - local.resident_estimated_bytes - headroom;
        resident.foundation = Arc::new(PreparedTermFoundation {
            catalogs: resident.foundation.catalogs.clone(),
            corpus: resident.foundation.corpus.clone(),
            bytes: resident.foundation.bytes + extra,
        });
        local.resident_estimated_bytes += extra;
        f.registry
            .publish_if_unchanged(
                Some(binding.generation()),
                PreparedServingSnapshot::local_snapshot(local),
            )
            .unwrap();
    }

    #[test]
    fn replacement_reserves_the_second_cache_prefix_growth_and_global_ranking_evidence() {
        let term = nine_target_terms().remove(0);
        for scenario in ["initial", "growth", "signatures"] {
            let f = Fixture::new(std::slice::from_ref(&term), 0);
            let old = f.select(&term, Duration::ZERO).unwrap();
            let mut prior = old.local().unwrap().without_term().unwrap();
            drop(old);
            let registry = PreparedServingRegistry::for_runtime(ServiceRuntimeV1::Local);
            let next_dir = |old: &PreparedLocalSnapshot| {
                PreparedLocalSnapshot::from_parts(
                    old.window.clone(),
                    None,
                    LocalRanking::default(),
                    None,
                )
                .unwrap()
            };
            let baseline = prior.resident_estimated_bytes + PreparedLocalSnapshot::wrapper_bytes();
            let headroom = if scenario == "initial" {
                64
            } else {
                size_of::<PreparedFtsIndex>() as u64
                    + arc_header_bytes()
                    + RankingEvidence::upper_bound(&prior.window.source.targets)
                    + 4 * 32
                    + 64
            };
            let extra = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
                - baseline
                - PREPARED_SQLITE_CACHE_BYTE_BUDGET
                - headroom;
            Arc::make_mut(&mut prior.window).bytes += extra;
            let before = registry
                .publish_if_unchanged(
                    None,
                    PreparedServingSnapshot::local_snapshot(prior.without_term().unwrap()),
                )
                .unwrap();
            drop(prior);
            let old = before.local().unwrap();
            let mut next = next_dir(old);
            assert_eq!(
                PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
                    - registry.allocations.retained().bytes
                    - PreparedLocalSnapshot::wrapper_bytes(),
                PREPARED_SQLITE_CACHE_BYTE_BUDGET + headroom
            );
            let writer = Connection::open(f.directory.path().join("calendar.db")).unwrap();
            let rows = if scenario == "growth" { 641 } else { 60 };
            let tx = writer.unchecked_transaction().unwrap();
            for i in 0..rows {
                let owner = if scenario == "signatures" {
                    format!("9{}/NB", 2000 + i)
                } else {
                    format!("{term}/NB")
                };
                tx.execute("INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
                    VALUES (?1,'01:198:111',?2,1,'added')",params![owner,format!("v1:{i:064x}")]).unwrap();
            }
            tx.commit().unwrap();
            FTS_PREFIX_CAPACITY.set(0);
            FTS_DATABASES_OPENED.set(0);
            let result = LocalBuilder {
                registry: &registry,
                runtime: &f.runtime,
                open_runtime: &f.routes.open_runtime(),
                isolate: true,
                cancellation: None,
            }
            .update_ranking(
                &f.routes.storage().lock().unwrap(),
                &mut next,
                old,
                old.ranking.revision + 1,
                true,
            );
            if scenario == "growth" {
                result
                    .unwrap()
                    .unwrap()
                    .finish(&f.routes.storage().lock().unwrap(), &next, true, None)
                    .unwrap();
                assert_eq!(FTS_PREFIX_CAPACITY.get(), 6);
                assert_eq!(FTS_DATABASES_OPENED.get(), 1);
            } else {
                assert!(
                    matches!(result, Err(PreparedServingError::TermDrainRequired)),
                    "{scenario}"
                );
                assert_eq!(FTS_DATABASES_OPENED.get(), 0, "{scenario}");
                assert_eq!(FTS_PREFIX_CAPACITY.get(), 0, "{scenario}");
                assert!(next.fts.is_none() && next.ranking.signatures.is_none());
            }
            assert!(Arc::ptr_eq(
                &before,
                &registry.snapshot_for_rebuild().unwrap()
            ));
            assert!(
                registry.residency_metrics().unwrap().peak_estimated_bytes
                    <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
            );
        }
    }

    #[test]
    fn cold_index_uses_one_exact_prefix_allocation_with_320_kib_available() {
        let term = nine_target_terms().remove(0);
        let mut f = Fixture::new(std::slice::from_ref(&term), 0);
        let db = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        db.execute_batch("WITH RECURSIVE rows(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM rows WHERE i<524288)
            INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
            SELECT '92005/NB','01:198:111',printf('v1:%064x',i),1,'historic' FROM rows").unwrap();
        let mut directory = f
            .registry
            .snapshot_for_rebuild()
            .unwrap()
            .local()
            .unwrap()
            .without_term()
            .unwrap();
        let pad = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
            - directory.resident_estimated_bytes
            - (320 << 10);
        Arc::make_mut(&mut directory.window).bytes += pad;
        f.registry = Arc::new(PreparedServingRegistry::for_runtime(
            ServiceRuntimeV1::Local,
        ));
        f.registry
            .publish_if_unchanged(
                None,
                PreparedServingSnapshot::local_snapshot(directory.without_term().unwrap()),
            )
            .unwrap();
        drop(directory);
        FTS_DATABASES_OPENED.set(0);
        FTS_PREFIX_CAPACITY.set(0);
        let selected = f.select(&term, Duration::ZERO).unwrap();
        assert_eq!(selected.resident_term(), Some(&term));
        let index = selected.local().unwrap().fts.as_ref().unwrap();
        assert_eq!(index.prefixes.as_ref().unwrap().len(), 4097);
        assert_eq!(index.prefix_bytes(), 4097 * 32);
        assert_eq!(FTS_PREFIX_CAPACITY.get(), 4097);
        assert_eq!(FTS_DATABASES_OPENED.get(), 1);
        assert_eq!(f.metrics().budget_rejections, 0);
    }

    #[test]
    fn first_demand_masks_a_damaged_partition_before_copying_a_large_discovery() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let db = f.routes.storage();
        let healthy = product_target_keys(&terms[0]).remove(0);
        let bad = product_target_keys(&terms[1]).remove(0);
        for k in product_target_keys(&terms[2]).into_iter().take(2) {
            let c = serde_json::json!({"campusCode":k.campus(),"courseString":"01:198:111","subject":"198","title":"Catalog",
                "coreCodes":[{"code":"X","description":"z".repeat(25<<20)}],"sections":[]});
            publish_catalog_body(
                &mut db.lock().unwrap(),
                &k,
                serde_json::to_vec(&[c]).unwrap(),
            );
            publish_target_open_lkg(&mut db.lock().unwrap(), &k);
        }
        let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(old.local().unwrap().fts.is_none());
        assert!((400 << 20..402 << 20).contains(&old.resident_estimated_bytes()));
        let previous = Arc::downgrade(&old.local().unwrap().window.payload);
        drop(old);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute(
            "UPDATE catalog_course_fts SET fingerprint='invalid' WHERE target_id=?1",
            [target_id(&bad)],
        )
        .unwrap();
        FTS_DATABASES_OPENED.set(0);
        assert_eq!(
            search_term(&f, healthy.term(), Some(healthy.campus().as_str())).status(),
            200
        );
        let next = f.registry.snapshot_for_rebuild().unwrap();
        assert!(next.is_resident(&healthy) && next.fts_failed_targets().contains(&bad));
        assert!(!next.discovery().targets.iter().any(|t| t.key == bad));
        assert!(previous.upgrade().is_none());
        assert_eq!(FTS_DATABASES_OPENED.get(), 1);
        assert!(f.metrics().peak_estimated_bytes <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    #[test]
    fn masking_a_partition_does_not_acknowledge_an_unread_first_open() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let db = f.routes.storage();
        let pending = product_target_keys(&terms[1]).remove(0);
        let bad = product_target_keys(&terms[0]).remove(1);
        publish_target_catalog(&mut db.lock().unwrap(), &pending, 7);
        drop(f.routes.rebuild_prepared_serving_snapshot().unwrap());
        let (demand, _worker) = super::super::tests::controlled_publications(&f.registry);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute(
            "UPDATE catalog_course_fts SET fingerprint='bad' WHERE target_id=?1",
            [target_id(&bad)],
        )
        .unwrap();
        let scan = db
            .lock()
            .unwrap()
            .verify_course_fts(true, || Ok(()))
            .unwrap();
        let rank = {
            let mut dirty = f.registry.dirty_state().unwrap();
            dirty.staged_revision = Some(dirty.commit_revision);
            dirty.ranking_revision
        };
        let receipt = demand.begin_open_publication(pending.clone()).unwrap();
        publish_target_open_lkg(&mut db.lock().unwrap(), &pending);
        receipt.commit();
        let open_runtime = f.routes.open_runtime();
        let builder = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &open_runtime,
            cancellation: None,
            isolate: true,
        };
        {
            let _writer = f.registry.writer();
            builder
                .apply_verified_mask(
                    &db,
                    None,
                    RankingMask {
                        partitions: scan.failed_targets.clone(),
                        ..Default::default()
                    },
                    rank,
                    scan_digest(Some(&scan)),
                )
                .unwrap();
        }
        assert!(
            !f.registry
                .snapshot_for_rebuild()
                .unwrap()
                .is_ready(&pending)
        );
        let dirty = f.registry.dirty_state().unwrap();
        assert_eq!(dirty.staged_revision, None);
        let epochs = BTreeMap::from([(
            pending.clone(),
            dirty.open_epochs[&pending].keys().copied().collect(),
        )]);
        drop(dirty);
        let next = builder
            .refresh(
                &db,
                LocalRefresh::Open(std::slice::from_ref(&pending), Some(&epochs)),
                None,
            )
            .unwrap();
        assert!(next.is_ready(&pending));
        assert!(f.registry.dirty_state().unwrap().open_epochs.is_empty());
    }

    #[test]
    fn exclusive_mask_rejection_preserves_the_original_publication_and_gates() {
        let f = Fixture::new(&[], 0);
        let db = f.routes.storage();
        let registry = PreparedServingRegistry::for_runtime(ServiceRuntimeV1::Local);
        let r = &registry;
        let bad = product_target_keys(&nine_target_terms()[0]).remove(0);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute("INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document) VALUES(?1,'01:198:111','bad',1,'bad')",[target_id(&bad)]).unwrap();
        let mut older = PreparedLocalSnapshot::directory(
            &mut db.lock().unwrap(),
            fixture_now(),
            None,
            true,
            None,
        )
        .unwrap();
        let current = PreparedLocalSnapshot::directory(
            &mut db.lock().unwrap(),
            fixture_now(),
            None,
            true,
            None,
        )
        .unwrap();
        let mut usage = LiveLocalBytes::default();
        usage.add(&older);
        usage.add(&current);
        let pad = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - usage.bytes;
        Arc::make_mut(&mut older.window).bytes += pad;
        older.resident_estimated_bytes += pad;
        let old = r
            .publish_if_unchanged(None, PreparedServingSnapshot::local_snapshot(older))
            .unwrap();
        let original = r
            .publish_if_unchanged(Some(&old), PreparedServingSnapshot::local_snapshot(current))
            .unwrap();
        let identity = Arc::as_ptr(&original);
        drop(original);
        let scan = db
            .lock()
            .unwrap()
            .verify_course_fts(true, || Ok(()))
            .unwrap();
        let revision = r.dirty_state().unwrap().ranking_revision;
        let before = r.dirty_state().unwrap().publication_id;
        let open_runtime = f.routes.open_runtime();
        let builder = LocalBuilder {
            registry: r,
            runtime: &f.runtime,
            open_runtime: &open_runtime,
            cancellation: None,
            isolate: true,
        };
        let apply = || {
            let _writer = r.writer();
            builder.apply_verified_mask(
                &db,
                None,
                RankingMask {
                    partitions: scan.failed_targets.clone(),
                    ..Default::default()
                },
                revision,
                scan_digest(Some(&scan)),
            )
        };
        assert!(matches!(
            apply(),
            Err(PreparedServingError::LiveGenerationOverlap)
        ));
        {
            let snapshot = r.snapshot_for_rebuild().unwrap();
            assert_eq!(Arc::as_ptr(&snapshot), identity);
            assert!(snapshot.fts_failed_targets().is_empty());
            let dirty = r.dirty_state().unwrap();
            assert_eq!(dirty.publication_id, before);
            assert!(dirty.full_epochs.is_empty() && dirty.resume_term.is_none());
        }
        drop(old);
        apply().unwrap();
        assert!(
            r.snapshot_for_rebuild()
                .unwrap()
                .fts_failed_targets()
                .contains(&bad)
        );
    }

    #[test]
    fn fts_sizing_and_population_share_one_wal_snapshot_and_reject_stale_results_after_release() {
        use bcsp_operational_storage::StorageTransactionState;
        for change in [
            "catalog",
            "later owners",
            "later text",
            "damaged partition",
            "empty",
        ] {
            let term = nine_target_terms().remove(0);
            let f = Fixture::new(std::slice::from_ref(&term), 0);
            let store = f.routes.storage();
            let reader = store
                .lock()
                .unwrap()
                .open_prepared_snapshot_reader()
                .unwrap()
                .unwrap();
            let writer = Connection::open(f.directory.path().join("calendar.db")).unwrap();
            writer.execute_batch("WITH RECURSIVE rows(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM rows WHERE i<260)
                INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
                SELECT '92003/NB','01:198:111',printf('v1:%064x',i),1,'old' FROM rows").unwrap();
            let old = prepare_immutable_fts(&reader, None, false, None).unwrap().0;
            writer.execute("UPDATE catalog_course_fts SET document='plan' WHERE rowid=(SELECT min(rowid) FROM catalog_course_fts)",[]).unwrap();
            if change == "empty" {
                writer
                    .execute("DELETE FROM catalog_course_fts", [])
                    .unwrap();
            }
            if change == "damaged partition" {
                writer.execute("UPDATE catalog_course_fts SET fingerprint='invalid' WHERE rowid=(SELECT min(rowid) FROM catalog_course_fts)",[]).unwrap();
            }
            FTS_DATABASES_OPENED.set(0);
            let mut planned = None;
            let mut prefix_bytes = 0;
            let (index, built) = prepare_immutable_fts_reserved(&reader,Some(&old),true,None,|bytes, report, _, _| {
                assert_eq!(reader.transaction_state().unwrap(), if change=="empty" { StorageTransactionState::None } else { StorageTransactionState::Read });
                planned=scan_digest(report);
                prefix_bytes=bytes;
                match change {
                    "catalog" => publish_target_catalog(&mut store.lock().unwrap(), &product_target_keys(&term)[0], 31),
                    "later text" => { writer.execute("UPDATE catalog_course_fts SET document='raced' WHERE rowid=(SELECT max(rowid) FROM catalog_course_fts)",[]).unwrap(); }
                    _ => {
                        writer.execute_batch("WITH RECURSIVE owners(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM owners WHERE i<55)
                        INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
                        SELECT printf('9%04d/NB',1900+i),'01:198:111',printf('v1:%064x',i),1,'new' FROM owners").unwrap();
                    }
                }
                Ok(())
            }).unwrap();
            assert_eq!(scan_digest(built.as_ref()), planned, "{change}");
            assert_eq!(index.prefix_bytes(), prefix_bytes);
            assert_eq!(FTS_DATABASES_OPENED.get(), 1);
            assert_eq!(
                reader.transaction_state().unwrap(),
                StorageTransactionState::None
            );
            assert!(
                matches!(
                    verify_scan_stamp(&reader, planned, true, None),
                    Err(PreparedServingError::PublicationChanged)
                ),
                "{change}"
            );
            assert_eq!(
                reader.transaction_state().unwrap(),
                StorageTransactionState::None
            );
        }
    }

    #[test]
    fn final_catalog_damage_retries_through_the_reserved_mask_before_copying_discovery() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let db = f.routes.storage();
        let keys = window_targets(&terms[..2]);
        for k in &keys[4..6] {
            let c = serde_json::json!({"campusCode":k.campus(),"courseString":"01:198:111","subject":"198","title":"Catalog",
                "coreCodes":[{"code":"X","description":"z".repeat(25<<20)}],"sections":[]});
            publish_catalog_body(
                &mut db.lock().unwrap(),
                k,
                serde_json::to_vec(&[c]).unwrap(),
            );
            publish_target_open_lkg(&mut db.lock().unwrap(), k);
        }
        let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(old.resident_estimated_bytes() > 350 << 20);
        let base = old.local().unwrap();
        let mut trial = base.without_term().unwrap();
        let v = trial
            .refresh_fts(&db.lock().unwrap(), Some(base), 0, true, None, &f.registry)
            .unwrap();
        let bad = &keys[3];
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        assert_eq!(sql.execute("UPDATE catalog_derivation_state SET derivation_version=5000000000 WHERE target_id=?1",[target_id(bad)]).unwrap(),1);
        assert!(matches!(
            v.finish(&db.lock().unwrap(), &trial, true, None),
            Err(PreparedServingError::PublicationChanged)
        ));
        assert!(Arc::ptr_eq(&trial.window.payload, &base.window.payload));
        let outgoing = Arc::downgrade(&base.window.payload);
        drop(trial);
        drop(old);
        assert_eq!(
            search_term(&f, keys[0].term(), Some(keys[0].campus().as_str())).status(),
            200
        );
        let next = f.registry.snapshot_for_rebuild().unwrap();
        assert!(
            next.unavailable_targets().contains(bad) && !next.fts_failed_targets().contains(bad)
        );
        assert!(next.fts_healthy() && next.is_resident(&keys[0]) && outgoing.upgrade().is_none());
        assert!(f.metrics().peak_estimated_bytes <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    #[test]
    fn malformed_historical_catalog_ids_do_not_affect_loads_or_grow_the_capacity_memo() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute_batch(
            "WITH RECURSIVE rows(i) AS(SELECT 1 UNION ALL SELECT i+1 FROM rows WHERE i<12000)
          INSERT INTO catalog_targets(target_id,term_id,campus_code,created_at,updated_at)
          SELECT printf('unusable-%d',i),printf('old%d',i),'NB','2026','2026' FROM rows",
        )
        .unwrap();
        let db = f.routes.storage();
        assert!(db.lock().unwrap().catalog_target_versions().is_err());
        let mut dir = f
            .registry
            .snapshot_for_rebuild()
            .unwrap()
            .local()
            .unwrap()
            .without_term()
            .unwrap();
        assert_eq!(
            f.select(&term, Duration::ZERO).unwrap().resident_term(),
            Some(&term)
        );
        let pad = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - dir.resident_estimated_bytes - 64;
        Arc::make_mut(&mut dir.window).bytes += pad;
        dir.resident_estimated_bytes += pad;
        let registry = PreparedServingRegistry::for_runtime(ServiceRuntimeV1::Local);
        FTS_DATABASES_OPENED.set(0);
        for _ in 0..2 {
            assert!(matches!(
                dir.refresh_fts(&db.lock().unwrap(), None, 0, true, None, &registry),
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
            ));
        }
        let saved = registry
            .allocations
            .ranking_rejection
            .lock()
            .unwrap()
            .unwrap();
        assert!(
            saved.corpus_digest.is_some() && !std::mem::needs_drop::<RankingCapacityRejection>()
        );
        assert!(size_of_val(&saved) <= 112);
        assert_eq!(FTS_DATABASES_OPENED.get(), 0);
    }

    #[test]
    fn historical_partition_damage_closes_only_global_keyword_ranking() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let key = &product_target_keys(&term)[0];
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute("INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document) VALUES('92003/NB','01:198:111','broken',1,'algorithms')",[]).unwrap();
        let binding = f.select(&term, Duration::ZERO).unwrap();
        let query: FilterSearchTextV1 = "algorithms".try_into().unwrap();
        assert!(binding.fts_healthy() && binding.local().unwrap().window.incomplete_ranking);
        assert!(matches!(
            binding.text_hit_plan(std::slice::from_ref(key), &query),
            Err(PreparedServingError::PreparedFtsUnavailable)
        ));
        let keyword = || {
            f.registry.snapshot_for(
                Some(std::slice::from_ref(key)),
                PreparedRead::KeywordSearch,
                Duration::ZERO,
            )
        };
        assert!(matches!(
            keyword(),
            Err(PreparedServingError::PreparedFtsUnavailable)
        ));
        assert!(
            f.registry
                .snapshot_for(
                    Some(std::slice::from_ref(key)),
                    PreparedRead::KeywordDictionary,
                    Duration::ZERO
                )
                .is_ok()
        );
        assert!(binding.keyword_exists(key, 1, "algorithms").unwrap());
        assert!(
            f.registry
                .active_read_within(&term, Duration::ZERO)
                .unwrap()
                .fts_healthy()
        );
        drop(binding);
        drop(f.publish_fresh_directory());
        assert!(matches!(
            keyword(),
            Err(PreparedServingError::PreparedFtsUnavailable)
        ));
        sql.execute("INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document) VALUES('unassigned','01:198:111','broken',1,'late')",[]).unwrap();
        let mixed = full_worker_pass(&f, &f.runtime).unwrap();
        assert!(!mixed.fts_healthy() && mixed.local().unwrap().window.incomplete_ranking);
        drop(mixed);
        sql.execute(
            "DELETE FROM catalog_course_fts WHERE target_id IN ('92003/NB','unassigned')",
            [],
        )
        .unwrap();
        drop(full_worker_pass(&f, &f.runtime).unwrap());
        assert!(keyword().is_ok());
        assert!(
            f.select(&term, Duration::ZERO)
                .unwrap()
                .text_hit_plan(std::slice::from_ref(key), &query)
                .is_ok()
        );
    }

    #[test]
    fn repeating_an_installed_mask_releases_the_old_rank_and_term() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let bad = product_target_keys(&terms[1]).remove(0);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute(
            "UPDATE catalog_course_fts SET fingerprint='broken' WHERE target_id=?1",
            [target_id(&bad)],
        )
        .unwrap();
        let bound = f.select(&terms[0], Duration::ZERO).unwrap();
        assert!(
            bound
                .local()
                .unwrap()
                .window
                .fts_failed_targets
                .contains(&bad)
        );
        let rank = Arc::downgrade(bound.local().unwrap().fts.as_ref().unwrap());
        drop(bound);
        let db = f.routes.storage();
        let scan = db
            .lock()
            .unwrap()
            .verify_course_fts(true, || Ok(()))
            .unwrap();
        let revision = f.registry.dirty_state().unwrap().ranking_revision;
        let _writer = f.registry.writer();
        LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &f.routes.open_runtime(),
            isolate: true,
            cancellation: None,
        }
        .apply_verified_mask(
            &db,
            None,
            RankingMask {
                partitions: BTreeSet::from([bad.clone()]),
                ..Default::default()
            },
            revision,
            scan_digest(Some(&scan)),
        )
        .unwrap();
        drop(_writer);
        let staged = f.registry.snapshot_for_rebuild().unwrap();
        assert!(staged.resident_term().is_none() && staged.local().unwrap().fts.is_none());
        assert!(rank.upgrade().is_none() && staged.fts_failed_targets().contains(&bad));
        drop(staged);
        assert!(
            full_worker_pass(&f, &f.runtime)
                .unwrap()
                .fts_failed_targets()
                .contains(&bad)
        );
    }

    #[test]
    fn a_private_window_is_masked_in_place_and_a_pinned_unpublished_payload_is_charged() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let db = f.routes.storage();
        let owner = product_target_keys(&terms[1]).remove(0);
        let bad = product_target_keys(&terms[2]).remove(0);
        let item = serde_json::json!({"campusCode":owner.campus(),"courseString":"01:198:111","subject":"198","title":"Catalog",
            "coreCodes":[{"code":"X","description":"z".repeat(25<<20)}],"sections":[]});
        publish_catalog_body(
            &mut db.lock().unwrap(),
            &owner,
            serde_json::to_vec(&[item]).unwrap(),
        );
        publish_target_open_lkg(&mut db.lock().unwrap(), &owner);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute(
            "UPDATE catalog_course_fts SET fingerprint='invalid' WHERE target_id=?1",
            [target_id(&bad)],
        )
        .unwrap();
        let mut dir = PreparedLocalSnapshot::directory(
            &mut db.lock().unwrap(),
            fixture_now(),
            None,
            true,
            None,
        )
        .unwrap();
        // Charge a second large surviving response field. Its backing allocation stays live via the unpublished pin.
        let w = Arc::make_mut(&mut dir.window);
        let p = Arc::make_mut(&mut w.payload);
        let large = p
            .discovery
            .core_code_dictionaries
            .iter_mut()
            .find(|d| d.target == owner)
            .unwrap();
        large.options[0].description =
            bcsp_contracts::CatalogFieldKnowledge::present("z".repeat(62 << 20));
        w.finish().unwrap();
        dir = dir.without_term().unwrap();
        let pinned = dir.window.payload.clone();
        let registry = PreparedServingRegistry::for_runtime(ServiceRuntimeV1::Local);
        FTS_DATABASES_OPENED.set(0);
        assert!(matches!(
            dir.refresh_fts(&db.lock().unwrap(), None, 0, true, None, &registry),
            Err(PreparedServingError::LiveGenerationOverlap)
        ));
        assert_eq!(FTS_DATABASES_OPENED.get(), 0);
        let before = Arc::as_ptr(&pinned);
        drop(pinned);
        let proof = dir
            .refresh_fts(&db.lock().unwrap(), None, 0, true, None, &registry)
            .unwrap();
        proof.finish(&db.lock().unwrap(), &dir, true, None).unwrap();
        assert_eq!(before, Arc::as_ptr(&dir.window.payload));
        assert!(dir.window.fts_failed_targets.contains(&bad));
    }

    #[test]
    fn healthy_fts_reserves_each_historical_owner_before_inserting_it() {
        let f = Fixture::new(&[], 0);
        let writer = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        writer.execute_batch("WITH RECURSIVE owners(i) AS(SELECT 1 UNION ALL SELECT i+1 FROM owners WHERE i<1200)
            INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
            SELECT printf('9%04d/NB',(i*499)%1200),'01:198:111',printf('v1:%064x',i),1,'old' FROM owners").unwrap();
        let db = f.routes.storage();
        let storage = db.lock().unwrap();
        let work = FtsWorkBudget {
            alone: PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - 8192,
            ..Default::default()
        };
        FTS_SIZING_OWNERS.set(0);
        FTS_DATABASES_OPENED.set(0);
        let result = prepare_local_fts(&work, &storage, None, true, None, |bytes, report, _, _| {
            assert_eq!(report.unwrap().signatures.corpus.row_count, 1200);
            work.check(bytes)
        });
        assert!(matches!(
            result,
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        assert!((1..64).contains(&FTS_SIZING_OWNERS.get()));
        assert_eq!(FTS_DATABASES_OPENED.get(), 0);
    }

    #[test]
    fn all_rejected_physical_fts_rows_build_an_empty_index_without_a_population_scan() {
        let f = Fixture::new(&nine_target_terms()[..1], 0);
        let db = f.routes.storage();
        let reader = db
            .lock()
            .unwrap()
            .open_prepared_snapshot_reader()
            .unwrap()
            .unwrap();
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute("UPDATE catalog_course_fts SET fingerprint='invalid'", [])
            .unwrap();
        FTS_SCAN_PASSES.set((0, 0, 0));
        FTS_DATABASES_OPENED.set(0);
        let (index, report) =
            prepare_immutable_fts_reserved(&reader, None, true, None, |bytes, scan, _, healthy| {
                assert_eq!(bytes, 0);
                assert!(healthy && !scan.unwrap().failed_targets.is_empty());
                Ok(())
            })
            .unwrap();
        assert!(index.healthy() && index.prefixes.is_none());
        assert_eq!(
            index
                .reader()
                .unwrap()
                .query_row("SELECT count(*) FROM prepared_course_fts", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(report.unwrap().signatures.corpus.row_count, 0);
        assert_eq!(
            (FTS_SCAN_PASSES.get(), FTS_DATABASES_OPENED.get()),
            ((1, 0, 0), 1)
        );
        assert!(matches!(
            prepare_immutable_fts_reserved(&reader, None, true, None, |_, _, _, _| Err(
                PreparedServingError::RebuildCancelled
            )),
            Err(PreparedServingError::RebuildCancelled)
        ));
        assert_eq!(FTS_DATABASES_OPENED.get(), 1);
        assert_eq!(
            reader.transaction_state().unwrap(),
            bcsp_operational_storage::StorageTransactionState::None
        );
    }

    #[test]
    fn a_fitting_new_directory_replaces_the_unpinned_old_one_before_index_allocation() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let db = f.routes.storage();
        let key = product_target_keys(&term).remove(0);
        let baseline = f.registry.snapshot_for_rebuild().unwrap();
        let mut prior = baseline.local().unwrap().without_ranking().unwrap();
        let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
        let receipt = demand.begin_target_publication(key.clone()).unwrap();
        publish_target_catalog(&mut db.lock().unwrap(), &key, 11);
        publish_target_open_lkg(&mut db.lock().unwrap(), &key);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute_batch("WITH RECURSIVE owners(i) AS(SELECT 1 UNION ALL SELECT i+1 FROM owners WHERE i<128)
            INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
            SELECT printf('9%04d/NB',i),'01:198:111',printf('v1:%064x',i),1,'rank' FROM owners").unwrap();
        let expected = PreparedLocalSnapshot::directory(
            &mut db.lock().unwrap(),
            fixture_now(),
            Some(&prior),
            true,
            None,
        )
        .unwrap();
        let w = Arc::make_mut(&mut prior.window);
        Arc::make_mut(&mut w.payload);
        let mut union = LiveLocalBytes::default();
        union.add(&expected);
        union.add(&prior);
        let pad = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - union.bytes - 6144;
        let w = Arc::make_mut(&mut prior.window);
        Arc::make_mut(&mut w.payload).bytes += pad;
        w.bytes += pad;
        prior.resident_estimated_bytes += pad;
        let outgoing = f
            .registry
            .publish_if_unchanged(
                Some(&baseline),
                PreparedServingSnapshot::local_snapshot(prior),
            )
            .unwrap();
        let old = Arc::downgrade(&outgoing.local().unwrap().window.payload);
        drop(outgoing);
        drop(baseline);
        drop(expected);
        receipt.commit();
        let snapshot = full_worker_pass(&f, &f.runtime).unwrap();
        assert!(old.upgrade().is_none() && snapshot.is_ready(&key));
        assert_eq!(snapshot.source().targets[&key].catalog_content_version, 2);
        assert!(snapshot.local().unwrap().fts.as_ref().unwrap().healthy());
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
    }

    #[test]
    fn repaired_partition_releases_discovery_when_the_new_ranking_is_oversized() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let db = f.routes.storage();
        let affected = product_target_keys(&terms[1]).remove(0);
        let healthy = product_target_keys(&terms[0]).remove(0);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute(
            "UPDATE catalog_course_fts SET fingerprint='broken' WHERE target_id=?1",
            [target_id(&affected)],
        )
        .unwrap();
        let old = f.select(&terms[0], Duration::ZERO).unwrap();
        assert!(old.fts_failed_targets().contains(&affected));
        let mut dir = old.local().unwrap().without_term().unwrap();
        let pad =
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - dir.resident_estimated_bytes - (512 << 10);
        let w = Arc::make_mut(&mut dir.window);
        let cached = Arc::make_mut(&mut w.payload)
            .cache
            .get_mut(&healthy)
            .unwrap();
        cached.content = Arc::new(cached.content.as_ref().clone());
        cached.bytes += pad;
        w.finish().unwrap();
        f.registry
            .publish_if_unchanged(
                Some(old.generation()),
                PreparedServingSnapshot::local_snapshot(dir.without_term().unwrap()),
            )
            .unwrap();
        drop(dir);
        drop(old);
        let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
        let ticket = demand.begin_target_publication(affected.clone()).unwrap();
        publish_target_catalog(&mut db.lock().unwrap(), &affected, 23);
        publish_target_open_lkg(&mut db.lock().unwrap(), &affected);
        sql.execute_batch("WITH RECURSIVE owners(i) AS(SELECT 1 UNION ALL SELECT i+1 FROM owners WHERE i<5000)
          INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
          SELECT printf('9%04d/NB',i),'01:198:111',printf('v1:%064x',i),1,'past' FROM owners").unwrap();
        ticket.commit();
        assert!(matches!(
            full_worker_pass(&f, &f.runtime),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        let next = f.registry.snapshot_for_rebuild().unwrap();
        assert!(
            next.is_ready(&affected)
                && next.fts_failed_targets().is_empty()
                && next.local().unwrap().fts.is_none()
        );
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
        assert_eq!(
            f.post(
                crate::PRODUCT_CATALOG_DISCOVERY_PATH,
                CatalogDiscoveryRequestV1::new()
            )
            .status(),
            200
        );
        assert!(matches!(
            f.select(&terms[0], Duration::ZERO),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
    }

    #[test]
    fn intrinsic_ranking_capacity_publishes_the_directory_and_only_blocks_heavy_reads() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let key = product_target_keys(&term).remove(0);
        drop(f.select(&term, Duration::ZERO).unwrap());
        let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
        let all = demand.begin_publication().unwrap();
        let campus = demand.begin_target_publication(key.clone()).unwrap();
        let db = f.routes.storage();
        publish_target_catalog(&mut db.lock().unwrap(), &key, 15);
        publish_target_open_lkg(&mut db.lock().unwrap(), &key);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        for i in 0..60 {
            sql.execute("INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document) VALUES(?1,'01:198:111',?2,1,'entry')",
            params![format!("9{}/NB",2000+i),format!("v1:{i:064x}")]).unwrap();
        }
        all.commit();
        campus.commit();
        let plain = PreparedLocalSnapshot::directory(
            &mut db.lock().unwrap(),
            fixture_now(),
            None,
            true,
            None,
        )
        .unwrap();
        window_summary::exact_selector_growth(
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - plain.resident_estimated_bytes - 4096,
            || {},
        );
        drop(plain);
        let result = full_worker_pass(&f, &f.runtime);
        assert!(
            matches!(
                &result,
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
            ),
            "expected an intrinsic rejection, got {:?}",
            result.as_ref().map(|s| s.resident_estimated_bytes())
        );
        let current = f.registry.snapshot_for_rebuild().unwrap();
        assert!(
            current.fts_healthy()
                && current.local().unwrap().fts.is_none()
                && current.resident_term().is_none()
        );
        assert_eq!(current.source().targets[&key].catalog_content_version, 2);
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
        assert!(
            f.registry
                .active_read_within(&term, Duration::ZERO)
                .unwrap()
                .fts_healthy()
        );
        assert_eq!(
            f.post(
                crate::PRODUCT_CATALOG_DISCOVERY_PATH,
                CatalogDiscoveryRequestV1::new()
            )
            .status(),
            200
        );
        drop(current);
        FTS_ROWS_VISITED.set(0);
        assert!(matches!(
            f.select(&term, Duration::ZERO),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        let mut input = FilterValuesInputV1::for_term(term);
        input.text = Some("algorithms".try_into().unwrap());
        let search = bcsp_contracts::CourseQueryRequestV1 {
            filters: FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap()),
            page: Default::default(),
            sort: Default::default(),
        };
        assert_eq!(
            f.post(crate::PRODUCT_COURSE_SEARCH_PATH, search).status(),
            503
        );
        assert_eq!(FTS_ROWS_VISITED.get(), 0);
    }

    #[test]
    fn ranking_overflow_preserves_verified_health_and_heavy_only_admission() {
        let terms = nine_target_terms();
        for damage in ["none", "partition", "global"] {
            let f = Fixture::new(&terms, 0);
            let keys = window_targets(&terms);
            let probe = &keys[3];
            let broken = &keys[6];
            let old = f.select(&terms[0], Duration::ZERO).unwrap();
            let mut base = old.local().unwrap().without_term().unwrap();
            let w = Arc::make_mut(&mut base.window);
            if damage == "none" {
                w.record_heavy_failure(probe, HeavyComponent::Catalog);
                w.heavy_failures.get_mut(probe).unwrap().probe_pending = true;
                w.capacity_targets.insert(probe.clone());
            }
            let cache = Arc::make_mut(&mut w.payload)
                .cache
                .get_mut(&keys[1])
                .unwrap();
            cache.content = Arc::new(cache.content.as_ref().clone());
            cache.bytes += PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
                - base.resident_estimated_bytes
                - (512 << 10);
            w.finish().unwrap();
            let base = base.without_term().unwrap();
            f.registry
                .publish_if_unchanged(
                    Some(old.generation()),
                    PreparedServingSnapshot::local_snapshot(base),
                )
                .unwrap();
            drop(old);
            let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
            let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
            let receipt = demand.begin_target_publication(keys[0].clone()).unwrap();
            sql.execute_batch("WITH RECURSIVE owners(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM owners WHERE i<5000)
                INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
                SELECT printf('9%04d/NB',i),'01:198:111',printf('v1:%064x',i),1,'historic' FROM owners").unwrap();
            match damage {
                "partition" => {
                    sql.execute(
                        "UPDATE catalog_course_fts SET fingerprint='invalid' WHERE target_id=?1",
                        [target_id(broken)],
                    )
                    .unwrap();
                }
                "global" => {
                    sql.execute("INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document) VALUES('unassigned','01:198:111','broken',1,'row')",[]).unwrap();
                }
                _ => {}
            }
            receipt.commit();
            let outcome = full_worker_pass(&f, &f.runtime);
            assert!(
                matches!(
                    &outcome,
                    Err(PreparedServingError::ResidentBudgetExceeded { .. })
                ),
                "{damage}: {:?}",
                outcome.as_ref().map(|s| s.resident_estimated_bytes())
            );
            let next = f.registry.snapshot_for_rebuild().unwrap();
            assert!(next.local().unwrap().fts.is_none() && next.resident_term().is_none());
            assert_eq!(next.fts_healthy(), damage != "global", "{damage}");
            assert_eq!(
                next.fts_failed_targets().contains(broken),
                damage == "partition",
                "{damage}"
            );
            if damage == "none" {
                assert!(next.local().unwrap().directory_verified_capacity(probe));
                assert!(
                    f.registry
                        .dirty_state()
                        .unwrap()
                        .full_epochs
                        .values()
                        .all(|t| t.scope == CatalogScope::HeavyTarget(probe.clone()))
                );
                assert_eq!(
                    f.post(
                        crate::PRODUCT_CATALOG_DISCOVERY_PATH,
                        CatalogDiscoveryRequestV1::new()
                    )
                    .status(),
                    200
                );
            } else {
                let scope = if damage == "global" {
                    CatalogScope::Fts
                } else {
                    CatalogScope::Target(broken.clone())
                };
                assert!(
                    f.registry
                        .dirty_state()
                        .unwrap()
                        .full_epochs
                        .values()
                        .any(|t| t.scope == scope)
                );
            }
        }
    }

    #[test]
    fn sqlite_read_trap_distinguishes_catalog_metadata_from_an_uninstrumented_fts_scan() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let access = f.routes.storage();
        let db = access.lock().unwrap();
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute_batch("ALTER TABLE catalog_course_fts RENAME TO r9_fts_rows;
            CREATE VIEW catalog_course_fts AS SELECT rowid,RAISE(ABORT,'unexpected FTS read') AS target_id,course_string,fingerprint,content_version,document FROM r9_fts_rows;").unwrap();
        let versions = db.catalog_target_versions().unwrap();
        let version_slots =
            versions.capacity() * size_of::<bcsp_operational_storage::CatalogTargetVersion>();
        assert!(version_slots > 64);
        eprintln!(
            "Catalog metadata trap: {} targets, {} vector bytes before owned strings",
            versions.len(),
            version_slots
        );
        drop(versions);
        assert!(!db.catalog_derivation_versions().unwrap().is_empty());
        db.discovery_state().unwrap();
        FTS_ROWS_VISITED.set(0);
        let failure = db.course_fts_corpus_signature().unwrap_err();
        assert!(failure.to_string().contains("RAISE"), "{failure}");
        assert_eq!(FTS_ROWS_VISITED.get(), 0);
        sql.execute_batch(
            "DROP VIEW catalog_course_fts; ALTER TABLE r9_fts_rows RENAME TO catalog_course_fts;",
        )
        .unwrap();
        let restored = db.open_prepared_snapshot_reader().unwrap().unwrap();
        assert!(restored.course_fts_corpus_signature().unwrap().row_count > 0);
    }

    #[test]
    fn worker_free_historical_catalog_repair_expires_ranking_capacity_without_a_receipt() {
        let term = nine_target_terms().remove(0);
        let mut f = Fixture::new(std::slice::from_ref(&term), 0);
        let db = f.routes.storage();
        let history = TermCampusKey::try_new("92003", "NB").unwrap();
        publish_target_catalog(&mut db.lock().unwrap(), &history, 0);
        let dir = f
            .registry
            .snapshot_for_rebuild()
            .unwrap()
            .local()
            .unwrap()
            .without_term()
            .unwrap();
        let small = f.select(&term, Duration::ZERO).unwrap();
        let room = small.resident_estimated_bytes() - dir.resident_estimated_bytes + 4096;
        drop(small);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        let rows = (room / 32 + 2) * 128;
        sql.execute("WITH RECURSIVE rows(i) AS(SELECT 1 UNION ALL SELECT i+1 FROM rows WHERE i<?1)
             INSERT INTO catalog_course_fts(target_id,course_string,fingerprint,content_version,document)
             SELECT ?2,'01:198:111',printf('v1:%064x',i),1,'historic' FROM rows",params![i64::try_from(rows).unwrap(),target_id(&history)]).unwrap();
        let mut padded = dir;
        Arc::make_mut(&mut padded.window).bytes +=
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - padded.resident_estimated_bytes - room;
        let registries: [Arc<PreparedServingRegistry>; 2] = std::array::from_fn(|_| {
            let reg = Arc::new(PreparedServingRegistry::for_runtime(
                ServiceRuntimeV1::Local,
            ));
            reg.publish_if_unchanged(
                None,
                PreparedServingSnapshot::local_snapshot(padded.without_term().unwrap()),
            )
            .unwrap();
            reg
        });
        drop(padded);
        let prior = db.lock().unwrap().catalog_target_versions().unwrap();
        for registry in &registries {
            f.registry = registry.clone();
            assert!(matches!(
                f.select(&term, Duration::ZERO),
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
            ));
            FTS_ROWS_VISITED.set(0);
            FTS_DATABASES_OPENED.set(0);
            assert!(matches!(
                f.select(&term, Duration::ZERO),
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
            ));
            assert_eq!((FTS_ROWS_VISITED.get(), FTS_DATABASES_OPENED.get()), (0, 0));
        }
        publish_target_catalog(&mut db.lock().unwrap(), &history, 13);
        let next = db.lock().unwrap().catalog_target_versions().unwrap();
        assert_eq!(prior.iter().zip(&next).filter(|(a, b)| a != b).count(), 1);
        assert_eq!(
            next.iter()
                .find(|v| v.target == history)
                .unwrap()
                .current_content_version,
            2
        );
        for (i, registry) in registries.into_iter().enumerate() {
            f.registry = registry;
            if i == 1 {
                rebuild_prepared_serving_from_access(
                    &db,
                    &f.runtime,
                    &f.routes.open_runtime(),
                    ServiceRuntimeV1::Local,
                    &f.registry,
                )
                .unwrap();
            }
            assert_eq!(
                f.select(&term, Duration::ZERO).unwrap().resident_term(),
                Some(&term)
            );
            assert!(
                f.registry
                    .allocations
                    .ranking_rejection
                    .lock()
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn standalone_ranking_capacity_is_shared_by_foreground_and_worker_until_sources_change() {
        let term = nine_target_terms().remove(0);
        for worker_first in [false, true] {
            let mut f = Fixture::new(std::slice::from_ref(&term), 0);
            let mut dir = f
                .registry
                .snapshot_for_rebuild()
                .unwrap()
                .local()
                .unwrap()
                .without_term()
                .unwrap();
            dir.ranking.needs_verification = true;
            let pad = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - dir.resident_estimated_bytes - 64;
            let w = Arc::make_mut(&mut dir.window);
            Arc::make_mut(&mut w.payload);
            w.bytes += pad;
            f.registry = Arc::new(PreparedServingRegistry::for_runtime(
                ServiceRuntimeV1::Local,
            ));
            f.registry
                .publish_if_unchanged(
                    None,
                    PreparedServingSnapshot::local_snapshot(dir.without_term().unwrap()),
                )
                .unwrap();
            drop(dir);
            FTS_ROWS_VISITED.set(0);
            FTS_DATABASES_OPENED.set(0);
            let load = || f.select(&term, Duration::ZERO).map(drop);
            let worker = || full_worker_pass(&f, &f.runtime).map(drop);
            let first = if worker_first { worker() } else { load() };
            assert!(matches!(
                first,
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
            ));
            assert!(FTS_ROWS_VISITED.replace(0) > 0);
            let builds = f.metrics().term_builds_started;
            assert!(matches!(
                load(),
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
            ));
            assert!(matches!(
                worker(),
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
            ));
            assert_eq!(FTS_ROWS_VISITED.get(), 0);
            assert_eq!(FTS_DATABASES_OPENED.get(), 0);
            assert_eq!(f.metrics().term_builds_started, builds);
            assert_eq!(f.metrics().budget_rejections, 3);
            // A Catalog receipt invalidates the global ranking stamp, even for a previously
            // unloaded target. The unchanged capacity proof must no longer be used.
            let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
            let k = product_target_keys(&term).remove(0);
            let ticket = demand.begin_target_publication(k.clone()).unwrap();
            let storage = f.routes.storage();
            publish_target_catalog(&mut storage.lock().unwrap(), &k, 27);
            publish_target_open_lkg(&mut storage.lock().unwrap(), &k);
            ticket.commit();
            worker().unwrap();
            assert!(FTS_ROWS_VISITED.get() > 0);
            load().unwrap();
        }
    }

    #[test]
    fn unloaded_commit_replaces_the_ranking_before_a_near_limit_term_is_read_again() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        pad_resident(&f, &terms[0], 8 << 20);
        let old = Arc::downgrade(
            f.registry
                .snapshot()
                .unwrap()
                .local()
                .unwrap()
                .fts
                .as_ref()
                .unwrap(),
        );
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let key = product_target_keys(&terms[1]).remove(0);
        let ticket = demand.begin_target_publication(key.clone()).unwrap();
        let storage = f.routes.storage();
        publish_target_catalog(&mut storage.lock().unwrap(), &key, 0);
        publish_target_open_lkg(&mut storage.lock().unwrap(), &key);
        ticket.commit();
        let verified = full_worker_pass(&f, &f.runtime).unwrap();
        assert!(verified.is_ready(&key));
        assert!(verified.resident_term().is_none());
        let ranking = verified.local().unwrap().fts.as_ref().unwrap();
        assert!(old.upgrade().is_none());
        assert!(
            verified
                .local()
                .unwrap()
                .ranking
                .signatures
                .as_ref()
                .unwrap()
                .by_target
                .contains_key(&key)
        );
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
        let next = f.select(&terms[0], Duration::ZERO).unwrap();
        assert!(Arc::ptr_eq(
            ranking,
            next.local().unwrap().fts.as_ref().unwrap()
        ));
        assert_eq!(f.metrics().budget_rejections, 0);
    }

    #[test]
    fn window_growth_publishes_the_directory_and_memoizes_the_unchanged_term() {
        let terms = fifteen_target_terms(fixture_now());
        let f = Fixture::new(&terms[2..3], 0);
        let storage = f.routes.storage();
        let all = window_targets(&terms);
        {
            let mut db = storage.lock().unwrap();
            publish_selector_discovery(&mut db, &terms, &all);
            for key in all.iter().filter(|k| k.term() != &terms[2]) {
                publish_target_catalog(&mut db, key, 0);
            }
        }
        f.routes.rebuild_prepared_serving_snapshot().unwrap();
        pad_resident(&f, &terms[2], 8192);
        let signature = f
            .registry
            .snapshot()
            .unwrap()
            .local()
            .unwrap()
            .ranking
            .signatures
            .clone();
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        for key in all.iter().filter(|k| k.term() != &terms[2]) {
            let receipt = demand.begin_target_publication(key.clone()).unwrap();
            let mut db = storage.lock().unwrap();
            publish_target_catalog(&mut db, key, 0);
            publish_target_open_lkg(&mut db, key);
            drop(db);
            receipt.commit();
        }
        let next = full_worker_pass(&f, &f.runtime).unwrap();
        assert_eq!(next.local().unwrap().ranking.signatures, signature);
        assert_eq!(next.discovery().core_code_dictionaries.len(), 15);
        assert!(next.resident_term().is_none());
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
        let started = f.metrics().term_builds_started;
        assert!(matches!(
            f.select(&terms[2], Duration::ZERO),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        assert_eq!(f.metrics().term_builds_started, started);
        assert!(f.select(&terms[0], Duration::ZERO).is_ok());
    }

    #[test]
    fn clean_term_switch_executes_no_source_fts_row_visits() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        FTS_ROWS_VISITED.set(0);
        let first = f.select(&terms[0], Duration::ZERO).unwrap();
        let ranking = first.local().unwrap().fts.as_ref().unwrap().clone();
        assert!(FTS_ROWS_VISITED.get() > 0);
        drop(first);
        let db = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        db.execute_batch("ALTER TABLE catalog_course_fts RENAME TO original_ranking;
            CREATE VIEW catalog_course_fts AS SELECT rowid,target_id,course_string,fingerprint,content_version,document
            FROM original_ranking WHERE abs(CASE WHEN rowid>0 THEN -9223372036854775808 ELSE 0 END)").unwrap();
        assert!(
            db.query_row("SELECT document FROM catalog_course_fts LIMIT 1", [], |r| r
                .get::<_, String>(0))
                .is_err()
        );
        FTS_ROWS_VISITED.set(0);
        let next = f.select(&terms[1], Duration::ZERO).unwrap();
        assert_eq!(FTS_ROWS_VISITED.get(), 0);
        assert!(Arc::ptr_eq(
            &ranking,
            next.local().unwrap().fts.as_ref().unwrap()
        ));
    }

    fn corrupt_section(f: &Fixture, key: &TermCampusKey) -> (Connection, String) {
        let db = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        let original = db
            .query_row(
                "SELECT canonical_facts_json FROM catalog_sections WHERE target_id=?1",
                [target_id(key)],
                |r| r.get::<_, String>(0),
            )
            .unwrap();
        assert_eq!(
            db.execute(
                "UPDATE catalog_sections SET canonical_facts_json='[]' WHERE target_id=?1",
                [target_id(key)]
            )
            .unwrap(),
            1
        );
        (db, original)
    }

    fn fail_foreground_target(f: &Fixture, term: &TermId, key: &TermCampusKey) {
        let keys = product_target_keys(term);
        let dir = f
            .registry
            .snapshot_for(Some(&keys), PreparedRead::Catalog, Duration::ZERO)
            .unwrap();
        assert!(dir.is_ready(key));
        let result = f.registry.bind_requested(
            &f.routes.storage(),
            &f.runtime,
            &f.routes.open_runtime(),
            dir,
            &keys,
            PreparedRead::Catalog,
            Duration::ZERO,
        );
        assert!(matches!(
            result,
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        let current = f.registry.snapshot_for_rebuild().unwrap();
        assert!(
            current
                .local()
                .unwrap()
                .window
                .heavy_failures
                .contains_key(key)
        );
        assert!(!current.is_ready(key));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_campus_does_not_select_its_term_or_clear_through_unloaded_directory_refresh() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        let bad = product_target_keys(&terms[1]).remove(0);
        let (db, original) = corrupt_section(&f, &bad);
        fail_foreground_target(&f, &terms[1], &bad);
        assert_eq!(
            f.registry
                .dirty_state()
                .unwrap()
                .last_selected_term
                .as_ref(),
            Some(&terms[0])
        );
        assert_eq!(
            f.registry
                .active_read_within(&terms[0], Duration::ZERO)
                .unwrap()
                .active_term,
            terms[0]
        );
        assert!(!f.publish_fresh_directory().is_ready(&bad));
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        let worker = PreparedServingRebuildRuntime::spawn_with_clock(
            f.routes.storage(),
            FixedRefreshPolicyProvider::new(f.runtime.refresh_policy().unwrap()),
            f.runtime.counter_audience(),
            f.routes.open_runtime(),
            f.registry.clone(),
            fixture_now,
        );
        let other = product_target_keys(&terms[2]).remove(0);
        worker
            .demand()
            .begin_target_publication(other.clone())
            .unwrap()
            .commit();
        drop(
            f.registry
                .snapshot_for(
                    Some(std::slice::from_ref(&other)),
                    PreparedRead::Catalog,
                    Duration::from_secs(5),
                )
                .unwrap(),
        );
        let current = f.registry.snapshot_for_rebuild().unwrap();
        assert!(current.unavailable_targets().contains(&bad) && !current.is_resident(&bad));
        assert!(matches!(
            f.registry.snapshot_for(
                Some(std::slice::from_ref(&bad)),
                PreparedRead::Catalog,
                Duration::ZERO
            ),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        let publications = f.registry.publishes.load(Ordering::Acquire);
        tokio::time::sleep(Duration::from_millis(1150)).await;
        assert_eq!(publications, f.registry.publishes.load(Ordering::Acquire));
        drop(current);
        let ticket = worker.demand().begin_open_publication(bad.clone()).unwrap();
        record_target_open_failure(&mut f.routes.storage().lock().unwrap(), &bad);
        ticket.commit_without_readiness_change();
        until(|| {
            !f.registry
                .dirty_state()
                .unwrap()
                .open_epochs
                .contains_key(&bad)
        });
        assert!(!f.registry.snapshot_for_rebuild().unwrap().is_ready(&bad));
        assert!(
            f.registry
                .snapshot_for_rebuild()
                .unwrap()
                .local()
                .unwrap()
                .window
                .heavy_failures[&bad]
                .catalog
                .is_some()
        );
        db.execute(
            "UPDATE catalog_sections SET canonical_facts_json=?1 WHERE target_id=?2",
            params![original, target_id(&bad)],
        )
        .unwrap();
        // A new Catalog receipt rechecks the actual heavy fields before clearing the old fault.
        let catalog = worker
            .demand()
            .begin_target_publication(bad.clone())
            .unwrap();
        publish_target_catalog(&mut f.routes.storage().lock().unwrap(), &bad, 0);
        catalog.commit();
        let recovered = f.registry.snapshot_within(Duration::from_secs(5)).unwrap();
        assert!(recovered.is_ready(&bad));
        drop(recovered);
        assert!(
            f.select(&terms[1], Duration::from_secs(5))
                .unwrap()
                .is_resident(&bad)
        );
        worker.shutdown().await;
    }

    #[test]
    fn synchronous_repair_rechecks_heavy_data_and_retires_only_captured_recovery_epochs() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let key = product_target_keys(&terms[0]).remove(0);
        let (db, original) = corrupt_section(&f, &key);
        fail_foreground_target(&f, &terms[0], &key);
        let other = product_target_keys(&terms[1]).remove(0);
        let precommit = f.registry.mark_full_dirty(Some(other)).unwrap();
        db.execute(
            "UPDATE catalog_sections SET canonical_facts_json=?1 WHERE target_id=?2",
            params![original, target_id(&key)],
        )
        .unwrap();
        let recovered = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(recovered.is_ready(&key) && recovered.is_resident(&key));
        let dirty = f.registry.dirty_state().unwrap();
        assert!(dirty.worker.is_none());
        assert_eq!(
            dirty.full_epochs.keys().copied().collect::<Vec<_>>(),
            [precommit]
        );
        drop(dirty);
        f.registry.rollback_full_dirty(precommit);
        assert!(f.registry.snapshot().is_ok());
    }

    #[test]
    fn synchronous_fts_recovery_verifies_the_repaired_source_and_opens_keyword_admission() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        let db = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        let (row, owner) = db
            .query_row(
                "SELECT rowid,target_id FROM catalog_course_fts ORDER BY rowid LIMIT 1",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap();
        db.execute(
            "UPDATE catalog_course_fts SET target_id='invalid' WHERE rowid=?1",
            [row],
        )
        .unwrap();
        let failed = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(!failed.fts_healthy());
        drop(failed);
        assert!(
            f.registry
                .dirty_state()
                .unwrap()
                .full_epochs
                .values()
                .any(|t| t.recovery && t.scope == CatalogScope::Fts)
        );
        assert!(f.publish_fresh_directory().local().unwrap().fts.is_none());
        let still_damaged = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(!still_damaged.fts_healthy());
        assert!(
            f.registry
                .snapshot_for(None, PreparedRead::KeywordSearch, Duration::ZERO)
                .is_err()
        );
        drop(still_damaged);
        db.execute(
            "UPDATE catalog_course_fts SET target_id=?1 WHERE rowid=?2",
            params![owner, row],
        )
        .unwrap();
        let repaired = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(
            repaired.fts_healthy() && repaired.local().unwrap().fts.as_ref().unwrap().healthy()
        );
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
        assert!(
            f.registry
                .snapshot_for(None, PreparedRead::KeywordSearch, Duration::ZERO)
                .is_ok()
        );
    }

    #[test]
    fn disjoint_open_commit_during_resident_projection_does_not_supersede_the_scoped_swap() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        let active = product_target_keys(&terms[0]).remove(0);
        let other = product_target_keys(&terms[1]).remove(0);
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let ticket = demand.begin_open_publication(active.clone()).unwrap();
        let storage = f.routes.storage();
        record_target_open_failure(&mut storage.lock().unwrap(), &active);
        ticket.commit_without_readiness_change();
        let dirty = f.registry.dirty_state().unwrap();
        let epochs = BTreeMap::from([(
            active.clone(),
            dirty.open_epochs[&active].keys().copied().collect(),
        )]);
        let generation = dirty.worker_generation;
        drop(dirty);
        let once = AtomicBool::new(false);
        let runtime = SharedRuntimeContext::new(f.runtime.counter_audience(), fixture_now, || {
            if !once.swap(true, Ordering::Relaxed) {
                let ticket = demand.begin_open_publication(other.clone()).unwrap();
                record_target_open_failure(&mut storage.lock().unwrap(), &other);
                ticket.commit_without_readiness_change();
            }
            Ok(f.runtime.refresh_policy().unwrap())
        });
        let updated = LocalBuilder {
            registry: &f.registry,
            runtime: &runtime,
            open_runtime: &f.routes.open_runtime(),
            cancellation: None,
            isolate: true,
        }
        .refresh(
            &storage,
            LocalRefresh::Open(std::slice::from_ref(&active), Some(&epochs)),
            Some(WorkerBuild {
                generation,
                full_epochs: None,
            }),
        )
        .unwrap();
        assert!(
            updated
                .overlay(&active)
                .unwrap()
                .last_failure_attempt_sequence
                .is_some()
        );
        let dirty = f.registry.dirty_state().unwrap();
        assert!(!dirty.open_epochs.contains_key(&active) && dirty.open_epochs.contains_key(&other));
    }

    #[test]
    fn inactive_open_retirement_ignores_a_disjoint_commit_after_revision_capture() {
        // Run the second commit from lock_operational, after the worker sampled revisions.
        struct InterleavedAccess {
            db: crate::SharedProductStorage,
            second: Mutex<Option<PreparedOpenPublicationBarrier>>,
            key: TermCampusKey,
        }
        impl crate::ProductStorageAccess for InterleavedAccess {
            type Guard<'a> = MutexGuard<'a, OperationalStorage>;
            fn lock_operational(&self) -> Result<Self::Guard<'_>, crate::ProductStorageLockError> {
                let mut db = self.db.lock().map_err(|_| crate::ProductStorageLockError)?;
                if let Some(ticket) = self.second.lock().unwrap().take() {
                    record_target_open_failure(&mut db, &self.key);
                    ticket.commit_without_readiness_change();
                }
                Ok(db)
            }
        }
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let old = f.select(&terms[0], Duration::ZERO).unwrap();
        let inactive = product_target_keys(&terms[1]).remove(0);
        let other = product_target_keys(&terms[2]).remove(0);
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let first = demand.begin_open_publication(inactive.clone()).unwrap();
        record_target_open_failure(&mut f.routes.storage().lock().unwrap(), &inactive);
        first.commit_without_readiness_change();
        let second = demand.begin_open_publication(other.clone()).unwrap();
        let dirty = f.registry.dirty_state().unwrap();
        let epochs = BTreeMap::from([(
            inactive.clone(),
            dirty.open_epochs[&inactive].keys().copied().collect(),
        )]);
        let generation = dirty.worker_generation;
        drop(dirty);
        let interleaved = InterleavedAccess {
            db: f.routes.storage(),
            second: Mutex::new(Some(second)),
            key: other.clone(),
        };
        let same = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &f.routes.open_runtime(),
            cancellation: None,
            isolate: true,
        }
        .refresh(
            &interleaved,
            LocalRefresh::Open(std::slice::from_ref(&inactive), Some(&epochs)),
            Some(WorkerBuild {
                generation,
                full_epochs: None,
            }),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&same, old.generation()));
        let dirty = f.registry.dirty_state().unwrap();
        assert!(
            !dirty.open_epochs.contains_key(&inactive) && dirty.open_epochs.contains_key(&other)
        );
    }

    #[test]
    fn global_fallback_checks_resident_open_and_the_ordered_unloaded_fts_partition() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let binding = f.select(&terms[0], Duration::ZERO).unwrap();
        let storage = f.routes.storage();
        let matches = |snapshot: &PreparedServingSnapshot| {
            snapshot
                .authoritative_foundation_matches(
                    &mut storage.lock().unwrap(),
                    fixture_now(),
                    None,
                    &PreparedRebuildCancellation::default(),
                )
                .unwrap()
        };
        assert!(matches(&binding));
        let active = product_target_keys(&terms[0]).remove(0);
        record_target_open_failure(&mut storage.lock().unwrap(), &active);
        assert!(!matches(&binding));
        drop(binding);
        let fresh = rebuild_prepared_open_from_access(
            &storage,
            &f.runtime,
            &f.routes.open_runtime(),
            &[active],
            &f.registry,
        )
        .unwrap();
        assert!(matches(&fresh));
        let db = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        let other = product_target_keys(&terms[1]).remove(0);
        assert!(
            db.execute(
                "UPDATE catalog_course_fts SET document='changed ranking' WHERE target_id=?1",
                [target_id(&other)]
            )
            .unwrap()
                > 0
        );
        assert!(!matches(&fresh));
    }

    #[test]
    fn rollover_without_a_selection_uses_the_open_workers_current_term() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let now = (1..100)
            .map(|d| fixture_now() + time::Duration::days(d))
            .find(|now| {
                RutgersTermWindow::at(*now, RutgersTermWindowScope::Local)
                    .unwrap()
                    .current_term()
                    != &terms[0]
            })
            .unwrap();
        let calendar = RutgersTermWindow::at(now, RutgersTermWindowScope::Local).unwrap();
        let key = product_target_keys(calendar.current_term()).remove(0);
        let before = f.registry.snapshot().unwrap();
        let runtime = SharedRuntimeContext::new(
            f.runtime.counter_audience(),
            move || now,
            FixedRefreshPolicyProvider::new(f.runtime.refresh_policy().unwrap()),
        );
        let storage = f.routes.storage();
        record_target_open_failure(&mut storage.lock().unwrap(), &key);
        let after = rebuild_prepared_open_from_access(
            &storage,
            &runtime,
            &f.routes.open_runtime(),
            std::slice::from_ref(&key),
            &f.registry,
        )
        .unwrap();
        assert!(!Arc::ptr_eq(before.generation(), &after));
        assert!(after.local().unwrap().window.open[&key].failure.is_some());
        assert_eq!(
            &after.local().unwrap().window.current_term,
            calendar.current_term()
        );
        let visible: BTreeSet<_> = calendar
            .visible_terms()
            .iter()
            .flat_map(|t| product_target_keys(t.term()))
            .collect();
        assert!(visible.iter().eq(after.source().targets.keys()));
        assert!(
            after
                .discovery()
                .targets
                .iter()
                .all(|t| visible.contains(&t.key))
        );
        assert!(after.resident_term().is_none());
    }

    #[test]
    fn requests_after_a_failed_flight_enroll_in_a_new_cohort() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let mut dirty = f.registry.dirty_state().unwrap();
        let id = next_dirty_epoch(&mut dirty);
        dirty.flights.push_back(TermFlight {
            id,
            term: term.clone(),
            waiters: 1,
            phase: FlightPhase::Finished(Err(Arc::new(PreparedServingError::SnapshotRebuilding))),
        });
        drop(dirty);
        let enrolled = FlightWaiter {
            registry: &f.registry,
            id,
            leading: false,
        };
        std::thread::scope(|scope| {
            let next = scope.spawn(|| f.select(&term, Duration::ZERO));
            until(|| f.registry.dirty_state().unwrap().flights.len() == 2);
            drop(enrolled);
            assert_eq!(next.join().unwrap().unwrap().resident_term(), Some(&term));
        });
        assert_eq!(f.metrics().term_builds_started, 1);
    }

    #[test]
    fn open_metadata_update_shares_selector_capacity() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let binding = f.select(&term, Duration::ZERO).unwrap();
        let base = binding.local().unwrap();
        let mut window = base.window.clone();
        let w = Arc::make_mut(&mut window);
        Arc::make_mut(&mut w.payload).discovery.targets.reserve(300);
        w.finish().unwrap();
        let padded_bytes = w.bytes;
        let padded = Arc::new(PreparedServingSnapshot::local_snapshot(
            PreparedLocalSnapshot::from_parts(
                window,
                base.fts.clone(),
                base.ranking.clone(),
                base.resident.clone(),
            )
            .unwrap(),
        ));
        let storage = f.routes.storage();
        let key = product_target_keys(&term).remove(0);
        let mut db = storage.lock().unwrap();
        record_target_open_failure(&mut db, &key);
        let updated = rebuild_prepared_open_overlay(
            &mut db,
            &f.runtime,
            &f.routes.open_runtime(),
            &padded,
            std::slice::from_ref(&key),
        )
        .unwrap();
        let w = &updated.local().unwrap().window;
        let mut recomputed = w.as_ref().clone();
        recomputed.finish().unwrap();
        assert_eq!(w.bytes, recomputed.bytes);
        assert_eq!(w.bytes, padded_bytes);
        assert!(Arc::ptr_eq(
            &w.payload,
            &padded.local().unwrap().window.payload
        ));
    }

    fn search_term(f: &Fixture, term: &TermId, campus: Option<&str>) -> crate::ExtensionResponse {
        let mut input = FilterValuesInputV1::for_term(term.clone());
        input.campuses = campus.into_iter().map(|s| s.try_into().unwrap()).collect();
        let request = bcsp_contracts::CourseQueryRequestV1 {
            filters: FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap()),
            page: Default::default(),
            sort: Default::default(),
        };
        f.post(crate::PRODUCT_COURSE_SEARCH_PATH, request)
    }

    #[test]
    fn worker_free_http_and_synchronous_rebuild_both_repair_an_unloaded_campus_in_place() {
        let terms = nine_target_terms();
        for foreground in [true, false] {
            let f = Fixture::new(&terms[..1], 0);
            let bad = product_target_keys(&terms[1]).remove(0);
            let db = f.routes.storage();
            {
                let mut db = db.lock().unwrap();
                let mut selected = product_target_keys(&terms[0]);
                selected.push(bad.clone());
                publish_selector_discovery(&mut db, &terms[..2], &selected);
                publish_target_catalog(&mut db, &bad, 0);
                publish_target_open_lkg(&mut db, &bad);
            }
            f.routes.rebuild_prepared_serving_snapshot().unwrap();
            drop(f.select(&terms[0], Duration::ZERO).unwrap());
            let (sql, original) = corrupt_section(&f, &bad);
            assert_eq!(search_term(&f, &terms[1], None).status(), 503);
            drop(f.select(&terms[0], Duration::ZERO).unwrap());
            assert!(f.registry.dirty_state().unwrap().worker.is_none());
            sql.execute(
                "UPDATE catalog_sections SET canonical_facts_json=?1 WHERE target_id=?2",
                params![original, target_id(&bad)],
            )
            .unwrap();
            if foreground {
                let response = search_term(&f, &terms[1], None);
                assert_eq!(
                    response.status(),
                    200,
                    "{}",
                    String::from_utf8_lossy(response.body())
                );
                assert_eq!(
                    f.registry.snapshot().unwrap().resident_term(),
                    Some(&terms[1])
                );
            } else {
                let selected = f.registry.dirty_state().unwrap().last_selected_term.clone();
                let verified = f.routes.rebuild_prepared_serving_snapshot().unwrap();
                assert_eq!(verified.resident_term(), Some(&terms[0]));
                assert!(verified.is_ready(&bad) && !verified.is_resident(&bad));
                assert_eq!(
                    f.registry.dirty_state().unwrap().last_selected_term,
                    selected
                );
            }
            assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
        }
    }

    #[test]
    fn dormant_directory_cannot_release_a_damaged_fts_partition() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        let bad = product_target_keys(&terms[1]).remove(0);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        let (row, fingerprint): (i64, String) = sql
            .query_row(
                "SELECT rowid,fingerprint FROM catalog_course_fts WHERE target_id=?1 LIMIT 1",
                [target_id(&bad)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        sql.execute(
            "UPDATE catalog_course_fts SET fingerprint='bad' WHERE rowid=?1",
            [row],
        )
        .unwrap();
        let failed = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(failed.fts_healthy() && failed.fts_failed_targets().contains(&bad));
        drop(failed);
        let fresh = f.publish_fresh_directory();
        assert!(fresh.local().unwrap().fts.is_none() && fresh.fts_failed_targets().contains(&bad));
        drop(fresh);
        FTS_ROWS_VISITED.set(0);
        let still_failed = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(
            FTS_ROWS_VISITED.get() > 0
                && still_failed.fts_failed_targets().contains(&bad)
                && !still_failed.is_ready(&bad)
        );
        drop(still_failed);
        sql.execute(
            "UPDATE catalog_course_fts SET fingerprint=?1 WHERE rowid=?2",
            params![fingerprint, row],
        )
        .unwrap();
        let repaired = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(repaired.fts_failed_targets().is_empty() && repaired.is_ready(&bad));
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
    }

    #[test]
    fn first_ranking_shares_a_large_unchanged_window_and_a_fitting_old_ranking_can_stay_pinned() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let old = f.registry.snapshot().unwrap();
        let mut padded = old.local().unwrap().clone();
        let extra = 270 << 20;
        Arc::make_mut(&mut padded.window).bytes += extra;
        padded.resident_estimated_bytes += extra;
        let dir = f
            .registry
            .publish_if_unchanged(
                Some(old.generation()),
                PreparedServingSnapshot::local_snapshot(padded),
            )
            .unwrap();
        drop(old);
        let identity = Arc::downgrade(&dir.local().unwrap().window);
        drop(dir);
        let first = f.select(&terms[0], Duration::ZERO).unwrap();
        assert!(Weak::ptr_eq(
            &identity,
            &Arc::downgrade(&first.local().unwrap().window)
        ));
        let pinned = f
            .registry
            .publish_if_unchanged(
                Some(first.generation()),
                PreparedServingSnapshot::local_snapshot(
                    first.local().unwrap().without_term().unwrap(),
                ),
            )
            .unwrap();
        drop(first);
        let db = f.routes.storage();
        let changed = product_target_keys(&terms[1]).remove(0);
        publish_target_catalog(&mut db.lock().unwrap(), &changed, 16);
        publish_target_open_lkg(&mut db.lock().unwrap(), &changed);
        let next = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(!Arc::ptr_eq(
            pinned.local().unwrap().fts.as_ref().unwrap(),
            next.local().unwrap().fts.as_ref().unwrap()
        ));
        let b = f.select(&terms[1], Duration::ZERO).unwrap();
        assert!(b.is_resident(&changed));
        assert_eq!(f.metrics().budget_rejections, 0);
        assert!(f.metrics().peak_estimated_bytes <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    #[test]
    fn two_large_directories_exchange_only_after_the_external_current_pin_is_released() {
        let term = RutgersTermWindow::at(fixture_now(), RutgersTermWindowScope::Local)
            .unwrap()
            .current_term()
            .clone();
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let key = product_target_keys(&term).remove(0);
        let db = f.routes.storage();
        publish_selector_discovery(
            &mut db.lock().unwrap(),
            std::slice::from_ref(&term),
            std::slice::from_ref(&key),
        );
        window_summary::size_next_selector(280 << 20, || {});
        let first = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(first.local().unwrap().window.payload.bytes >= 280 << 20);
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let open = demand.begin_open_publication(key.clone()).unwrap();
        record_target_open_failure(&mut db.lock().unwrap(), &key);
        open.commit_without_readiness_change();
        let epochs = {
            let dirty = f.registry.dirty_state().unwrap();
            BTreeMap::from([(
                key.clone(),
                dirty.open_epochs[&key].keys().copied().collect(),
            )])
        };
        let open_runtime = f.routes.open_runtime();
        let builder = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &open_runtime,
            cancellation: None,
            isolate: true,
        };
        let second = builder
            .refresh(
                &db,
                LocalRefresh::Open(std::slice::from_ref(&key), Some(&epochs)),
                None,
            )
            .unwrap();
        let payload = &second.local().unwrap().window.payload;
        assert!(Arc::ptr_eq(payload, &first.local().unwrap().window.payload));
        assert!(second.local().unwrap().window.open[&key].failure.is_some());
        assert!(f.registry.dirty_state().unwrap().open_epochs.is_empty());
        let old_payload = Arc::downgrade(payload);
        drop(first);

        let receipt = demand.begin_target_publication(key.clone()).unwrap();
        publish_target_catalog(&mut db.lock().unwrap(), &key, 83);
        publish_target_open_lkg(&mut db.lock().unwrap(), &key);
        receipt.commit();
        assert!(matches!(
            builder.retire_directory(
                &db,
                second.clone(),
                LocalRefresh::Full,
                None,
                &BTreeSet::new()
            ),
            Err(PreparedServingError::LiveGenerationOverlap)
        ));
        assert!(Arc::ptr_eq(
            &second,
            &f.registry.snapshot_for_rebuild().unwrap()
        ));
        drop(second);
        window_summary::size_next_selector(280 << 20, move || {
            assert!(old_payload.upgrade().is_none())
        });
        let third = full_worker_pass(&f, &f.runtime).unwrap();
        assert!(third.local().unwrap().window.payload.bytes >= 280 << 20);
        assert_eq!(third.source().targets[&key].catalog_content_version, 2);
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
        assert_eq!(f.metrics().term_builds_started, 0);
        assert_eq!(f.metrics().budget_rejections, 0);
        assert!(f.metrics().peak_estimated_bytes <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    #[test]
    fn exclusive_checkpoint_retries_cancellation_and_publishes_with_64_bytes_free() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let db = f.routes.storage();
        let ready = product_target_keys(&terms[0]).remove(0);
        let pending = product_target_keys(&terms[1]).remove(0);
        publish_selector_discovery(
            &mut db.lock().unwrap(),
            &terms[..2],
            &[ready.clone(), pending.clone()],
        );
        publish_target_catalog(&mut db.lock().unwrap(), &pending, 1);
        let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        let reused = Arc::downgrade(&old.local().unwrap().window.cache[&ready].content);
        drop(old);
        let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
        let open = demand.begin_open_publication(pending.clone()).unwrap();
        publish_target_open_lkg(&mut db.lock().unwrap(), &pending);
        open.commit();
        let epochs = BTreeMap::from([(
            pending.clone(),
            f.registry.dirty_state().unwrap().open_epochs[&pending]
                .keys()
                .copied()
                .collect(),
        )]);
        let plain = PreparedLocalSnapshot::directory(
            &mut db.lock().unwrap(),
            fixture_now(),
            None,
            true,
            None,
        )
        .unwrap();
        let growth = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - 64 - plain.resident_estimated_bytes;
        drop(plain);
        let cancel = PreparedRebuildCancellation::default();
        let stop = cancel.clone();
        let registry = f.registry.clone();
        window_summary::exact_selector_growth(growth, move || {
            assert!(registry.current.read().unwrap().is_none());
            assert!(registry.dirty_state().unwrap().directory_closed);
            assert!(matches!(
                registry.snapshot_within(Duration::ZERO),
                Err(PreparedServingError::SnapshotRebuilding)
            ));
            stop.request();
        });
        let runtime = f.routes.open_runtime();
        let build = |cancellation| {
            LocalBuilder {
                registry: &f.registry,
                runtime: &f.runtime,
                open_runtime: &runtime,
                cancellation,
                isolate: true,
            }
            .refresh(
                &db,
                LocalRefresh::Open(std::slice::from_ref(&pending), Some(&epochs)),
                None,
            )
        };
        assert!(matches!(
            build(Some(&cancel)),
            Err(PreparedServingError::RebuildCancelled)
        ));
        assert!(f.registry.dirty_state().unwrap().directory_retry.is_some());
        let reg = f.registry.clone();
        window_summary::exact_selector_growth(growth, move || {
            assert!(reg.current.read().unwrap().is_none())
        });
        let next = build(None).unwrap();
        assert_eq!(
            next.resident_estimated_bytes(),
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - 64
        );
        assert!(next.is_ready(&pending) && next.resident_term().is_none());
        assert!(Arc::ptr_eq(
            &reused.upgrade().unwrap(),
            &next.local().unwrap().window.cache[&ready].content
        ));
        assert!(f.registry.snapshot_within(Duration::ZERO).is_ok());
        assert!(f.registry.dirty_state().unwrap().open_epochs.is_empty());
        assert!(f.metrics().peak_estimated_bytes <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    #[test]
    fn rollover_open_failure_and_synchronous_full_rebuild_can_retire_large_directories() {
        let terms = nine_target_terms();
        for rollover in [false, true] {
            let f = Fixture::new(&terms, 0);
            let db = f.routes.storage();
            let key = product_target_keys(&terms[1]).remove(0);
            publish_selector_discovery(
                &mut db.lock().unwrap(),
                &terms[..2],
                std::slice::from_ref(&key),
            );
            window_summary::size_next_selector(280 << 20, || {});
            let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
            let outgoing = Arc::downgrade(&old.local().unwrap().window.payload);
            drop(old);
            window_summary::size_next_selector(280 << 20, move || {
                assert!(outgoing.upgrade().is_none())
            });
            let next = if rollover {
                let now = (1..110)
                    .map(|d| fixture_now() + time::Duration::days(d))
                    .find(|n| {
                        RutgersTermWindow::at(*n, RutgersTermWindowScope::Local)
                            .unwrap()
                            .current_term()
                            != &terms[0]
                    })
                    .unwrap();
                let runtime = SharedRuntimeContext::new(
                    f.runtime.counter_audience(),
                    move || now,
                    FixedRefreshPolicyProvider::new(f.runtime.refresh_policy().unwrap()),
                );
                let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
                let receipt = demand.begin_open_publication(key.clone()).unwrap();
                record_target_open_failure(&mut db.lock().unwrap(), &key);
                receipt.commit_without_readiness_change();
                let epochs = BTreeMap::from([(
                    key.clone(),
                    f.registry.dirty_state().unwrap().open_epochs[&key]
                        .keys()
                        .copied()
                        .collect(),
                )]);
                let next = LocalBuilder {
                    registry: &f.registry,
                    runtime: &runtime,
                    open_runtime: &f.routes.open_runtime(),
                    isolate: true,
                    cancellation: None,
                }
                .refresh(
                    &db,
                    LocalRefresh::Open(std::slice::from_ref(&key), Some(&epochs)),
                    None,
                )
                .unwrap();
                assert_eq!(
                    &next.local().unwrap().window.current_term,
                    RutgersTermWindow::at(now, RutgersTermWindowScope::Local)
                        .unwrap()
                        .current_term()
                );
                assert!(f.registry.dirty_state().unwrap().open_epochs.is_empty());
                next
            } else {
                publish_target_catalog(&mut db.lock().unwrap(), &key, 29);
                publish_target_open_lkg(&mut db.lock().unwrap(), &key);
                assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
                let next = f.routes.rebuild_prepared_serving_snapshot().unwrap();
                assert_eq!(next.source().targets[&key].catalog_content_version, 2);
                next
            };
            assert!(next.resident_estimated_bytes() >= 280 << 20);
            assert!(f.registry.snapshot_within(Duration::ZERO).is_ok());
        }
    }

    #[test]
    fn exported_open_rebuild_retires_large_directories_without_a_receipt() {
        let terms = nine_target_terms();
        for rollover in [false, true] {
            let f = Fixture::new(&terms[..1], 0);
            let db = f.routes.storage();
            let key = product_target_keys(&terms[1]).remove(0);
            publish_selector_discovery(
                &mut db.lock().unwrap(),
                &terms[..2],
                std::slice::from_ref(&key),
            );
            publish_target_catalog(&mut db.lock().unwrap(), &key, 3);
            window_summary::size_next_selector(280 << 20, || {});
            let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
            let outgoing = Arc::downgrade(&old.local().unwrap().window.payload);
            drop(old);
            let now = if rollover {
                (1..110)
                    .map(|n| fixture_now() + time::Duration::days(n))
                    .find(|now| {
                        RutgersTermWindow::at(*now, RutgersTermWindowScope::Local)
                            .unwrap()
                            .current_term()
                            != &terms[0]
                    })
                    .unwrap()
            } else {
                publish_target_open_lkg(&mut db.lock().unwrap(), &key);
                fixture_now()
            };
            let runtime = SharedRuntimeContext::new(
                f.runtime.counter_audience(),
                move || now,
                FixedRefreshPolicyProvider::new(f.runtime.refresh_policy().unwrap()),
            );
            window_summary::size_next_selector(280 << 20, move || {
                assert!(outgoing.upgrade().is_none())
            });
            let next = rebuild_prepared_open_from_access(
                &db,
                &runtime,
                &f.routes.open_runtime(),
                std::slice::from_ref(&key),
                &f.registry,
            )
            .unwrap();
            assert_eq!(
                &next.local().unwrap().window.current_term,
                RutgersTermWindow::at(now, RutgersTermWindowScope::Local)
                    .unwrap()
                    .current_term()
            );
            if !rollover {
                assert!(next.is_ready(&key));
            }
            assert!(f.registry.snapshot_within(Duration::ZERO).is_ok());
            assert!(f.registry.dirty_state().unwrap().open_epochs.is_empty());
        }
    }

    #[test]
    fn cold_directory_binds_hidden_labels_before_restoring_repeated_term_labels() {
        let term = nine_target_terms().remove(0);
        let keys = product_target_keys(&term);
        let f = Fixture::new(&[], 0);
        let db = f.routes.storage();
        let mut store = db.lock().unwrap();
        publish_selector_with_term_label(
            &mut store,
            std::slice::from_ref(&term),
            &keys,
            Some(&"t".repeat(512)),
        );
        for k in &keys {
            if k == keys.last().unwrap() {
                let c = serde_json::json!({"campusCode":k.campus(),"courseString":"01:198:111","subject":SHARED_SUBJECT,"subjectDescription":"x".repeat(6000),"title":"Test","sections":[]});
                publish_catalog_body(&mut store, k, serde_json::to_vec(&[c]).unwrap());
            } else {
                publish_target_catalog(&mut store, k, 0);
            }
            publish_target_open_lkg(&mut store, k);
        }
        let directory =
            PreparedLocalSnapshot::directory(&mut store, fixture_now(), None, true, None).unwrap();
        let pad =
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - directory.resident_estimated_bytes - 64;
        drop(directory);
        window_summary::size_directory_source(pad as usize);
        let directory =
            PreparedLocalSnapshot::directory(&mut store, fixture_now(), None, true, None).unwrap();
        assert_eq!(directory.window.discovery.targets.len(), 3);
        assert!(directory.window.discovery.targets.iter().all(|r| {
            crate::query_service::known_value(&r.term_label)
                .unwrap()
                .len()
                == 512
        }));
        let size = directory.resident_estimated_bytes;
        assert_eq!(size, PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - 64);
    }

    #[test]
    fn disabled_subject_labels_on_a_ready_campus_leave_room_for_the_cold_directory() {
        use bcsp_contracts::{SystemTraceIdSource, TraceIdSource};
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let db = f.routes.storage();
        let mut db = db.lock().unwrap();
        let mut projection = db.published_discovery_snapshot().unwrap().snapshot;
        let source = projection.subjects[0].clone();
        for i in 0..300 {
            let mut subject = source.clone();
            subject.enabled = Some(false);
            subject.subject_code = format!("D{i}");
            subject.display_name = Some("x".repeat(512));
            subject.canonical_facts["enabled"]["value"] = serde_json::json!(false);
            subject.canonical_facts["display"]["value"] = serde_json::json!(subject.display_name);
            projection.subjects.push(subject);
        }
        db.apply_discovery_refresh(bcsp_operational_storage::DiscoveryRefreshCommand {
            observation_id: SystemTraceIdSource.next_trace_id(),
            started_at: FIXTURE_NOW_RFC3339.into(),
            completed_at: FIXTURE_NOW_RFC3339.into(),
            snapshot: projection,
        })
        .unwrap();
        let plain =
            PreparedLocalSnapshot::directory(&mut db, fixture_now(), None, true, None).unwrap();
        let pad = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - plain.resident_estimated_bytes - 64;
        drop(plain);
        window_summary::size_directory_source(pad as usize);
        let dir =
            PreparedLocalSnapshot::directory(&mut db, fixture_now(), None, true, None).unwrap();
        assert_eq!(
            dir.resident_estimated_bytes,
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - 64
        );
        assert!(
            dir.window
                .discovery
                .subjects
                .iter()
                .all(|s| !s.code.as_str().starts_with('D'))
        );
    }

    #[test]
    fn discarded_selector_subject_capacity_is_released_before_directory_reservation() {
        let terms = nine_target_terms();
        let f = Fixture::new(&[], 0);
        let db = f.routes.storage();
        let keys: Vec<_> = terms.iter().flat_map(product_target_keys).collect();
        publish_selector_discovery(&mut db.lock().unwrap(), &terms, &keys);
        publish_target_catalog(&mut db.lock().unwrap(), &keys[0], 0);
        publish_target_open_lkg(&mut db.lock().unwrap(), &keys[0]);
        let build = || {
            PreparedLocalSnapshot::directory(
                &mut db.lock().unwrap(),
                fixture_now(),
                None,
                true,
                None,
            )
        };
        let first = build().unwrap();
        assert_eq!(first.window.discovery.subjects.len(), 1);
        assert!(keys.len() > first.window.discovery.subjects.len());
        let pad = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - first.resident_estimated_bytes - 64;
        drop(first);
        window_summary::exact_selector_growth(pad, || {});
        let fit = build().unwrap();
        assert_eq!(fit.window.discovery.subjects.capacity(), 1);
        assert_eq!(
            fit.resident_estimated_bytes,
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - 64
        );
    }

    #[test]
    fn selector_hidden_catalog_label_is_reserved_before_binding_and_released_after_merge() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(&[], 0);
        let key = product_target_keys(&term).remove(0);
        let db = f.routes.storage();
        publish_selector_discovery(
            &mut db.lock().unwrap(),
            std::slice::from_ref(&term),
            std::slice::from_ref(&key),
        );
        let course = serde_json::json!({"campusCode":key.campus(),"courseString":"01:198:111","subject":SHARED_SUBJECT,
            "subjectDescription":"x".repeat(16<<20),"title":"Algorithms","sections":[]});
        let body = serde_json::to_vec(&[course]).unwrap();
        let publish = |body| {
            let mut command = catalog_body_command(&key, body);
            // The persisted search document has a separate size limit. Keep the authentic
            // large Catalog label and supply a small, valid FTS document for this fixture.
            command.snapshot.course_variants[0].search_document = "Algorithms".into();
            db.lock()
                .unwrap()
                .apply_catalog_refresh(
                    command,
                    bcsp_operational_storage::EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
                    bcsp_catalog::CATALOG_DERIVATION_VERSION,
                )
                .unwrap();
        };
        publish(body.clone());
        publish_target_open_lkg(&mut db.lock().unwrap(), &key);
        let plain = PreparedLocalSnapshot::directory(
            &mut db.lock().unwrap(),
            fixture_now(),
            None,
            true,
            None,
        )
        .unwrap();
        let pad =
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - plain.resident_estimated_bytes - (8 << 20);
        drop(plain);
        window_summary::exact_selector_growth(pad, || {});
        let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
        let receipt = demand.begin_target_publication(key.clone()).unwrap();
        publish(body);
        receipt.commit();
        let open = f.routes.open_runtime();
        let builder = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &open,
            isolate: true,
            cancellation: None,
        };
        let dirty = f.registry.dirty_state().unwrap();
        let ids = dirty.full_epochs.keys().copied().collect();
        let generation = dirty.worker_generation;
        drop(dirty);
        window_summary::BOUND_TARGETS.with(|v| v.borrow_mut().clear());
        let denied = builder.refresh_once(
            &db,
            LocalRefresh::Full,
            Some(WorkerBuild {
                generation,
                full_epochs: Some(&ids),
            }),
            Some(old.clone()),
            None,
        );
        assert!(matches!(
            denied,
            Err(PreparedServingError::DirectoryRetirementRequired { .. })
        ));
        assert!(window_summary::BOUND_TARGETS.with(|v| !v.borrow().contains(&key)));
        drop(old);
        let next = full_worker_pass(&f, &f.runtime).unwrap();
        assert!(next.resident_estimated_bytes() < 66 << 20);
        assert_eq!(
            crate::query_service::known_value(&next.discovery().subjects[0].label).unwrap(),
            SELECTOR_SUBJECT_LABEL
        );
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
    }

    #[test]
    fn first_open_accounts_for_the_incoming_catalog_labels_on_the_first_worker_pass() {
        let terms = nine_target_terms();
        let f = Fixture::new(&[], 0);
        let storage = f.routes.storage();
        let ready = product_target_keys(&terms[0]).remove(0);
        let pending = product_target_keys(&terms[1]).remove(0);
        let keys = [ready.clone(), pending.clone()];
        {
            let mut db = storage.lock().unwrap();
            publish_selector_discovery(&mut db, &terms[..2], &keys);
            for (k, mib) in [(&ready, 20usize), (&pending, 36)] {
                let course = serde_json::json!({"campusCode":k.campus(),"courseString":"01:198:111","subject":"198",
                    "title":"Publication","coreCodes":[{"code":"X","description":"z".repeat(mib<<20)}],"sections":[]});
                let body = serde_json::to_vec(&[course]).unwrap();
                publish_catalog_body(&mut db, k, body);
            }
            publish_target_open_lkg(&mut db, &ready);
        }
        let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(old.is_ready(&ready) && !old.is_ready(&pending));
        assert!((160 << 20..162 << 20).contains(&old.resident_estimated_bytes()));
        let outgoing = Arc::downgrade(&old.local().unwrap().window.payload);
        drop(old);
        let (demand, _guard) = super::super::tests::controlled_publications(&f.registry);
        let open = demand.begin_open_publication(pending.clone()).unwrap();
        publish_target_open_lkg(&mut storage.lock().unwrap(), &pending);
        open.commit();
        let epochs = BTreeMap::from([(
            pending.clone(),
            f.registry.dirty_state().unwrap().open_epochs[&pending]
                .keys()
                .copied()
                .collect(),
        )]);
        window_summary::BEFORE_SUMMARY.with(|hook| {
            hook.set(Some((
                pending.clone(),
                Box::new(move || assert!(outgoing.upgrade().is_none())),
            )))
        });
        let new = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &f.routes.open_runtime(),
            cancellation: None,
            isolate: true,
        }
        .refresh(
            &storage,
            LocalRefresh::Open(std::slice::from_ref(&pending), Some(&epochs)),
            None,
        )
        .unwrap();
        assert!(window_summary::BEFORE_SUMMARY.with(|hook| hook.take().is_none()));
        assert!(new.is_ready(&pending));
        assert!((448 << 20..450 << 20).contains(&new.resident_estimated_bytes()));
        let dicts = &new.discovery().core_code_dictionaries;
        for (k, n) in [(&ready, 20), (&pending, 36)] {
            let row = dicts.iter().find(|d| &d.target == k).unwrap();
            assert_eq!(
                crate::query_service::known_value(&row.options[0].description)
                    .unwrap()
                    .len(),
                n << 20
            );
        }
        assert!(f.registry.dirty_state().unwrap().open_epochs.is_empty());
        assert_eq!(f.metrics().term_builds_started, 0);
        assert_eq!(f.metrics().budget_rejections, 0);
        assert!(f.metrics().peak_estimated_bytes <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    #[test]
    fn first_open_retires_a_large_unpinned_selector_before_merging_new_readiness() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let storage = f.routes.storage();
        let ready = product_target_keys(&terms[0]).remove(0);
        let pending = product_target_keys(&terms[1]).remove(0);
        publish_selector_discovery(
            &mut storage.lock().unwrap(),
            &terms[..2],
            &[ready.clone(), pending.clone()],
        );
        publish_target_catalog(&mut storage.lock().unwrap(), &pending, 1);
        let original = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        let mut large = original.local().unwrap().without_term().unwrap();
        let w = Arc::make_mut(&mut large.window);
        let payload = Arc::make_mut(&mut w.payload);
        let cached = payload.cache.get_mut(&ready).unwrap();
        cached.content = Arc::new(cached.content.as_ref().clone());
        cached.bytes += 200 << 20;
        fn reserve_selector(s: &mut CatalogDiscoveryResponseV1) {
            s.targets.reserve_exact(
                (200usize << 20).div_ceil(size_of::<bcsp_contracts::CatalogTargetV1>()),
            );
        }
        reserve_selector(&mut payload.discovery);
        w.finish().unwrap();
        let old = f
            .registry
            .publish_if_unchanged(
                Some(&original),
                PreparedServingSnapshot::local_snapshot(large.without_term().unwrap()),
            )
            .unwrap();
        drop(large);
        drop(original);
        assert!(!old.is_ready(&pending));
        assert!(old.resident_estimated_bytes() >= 400 << 20);
        let previous = Arc::downgrade(&old.local().unwrap().window.payload);
        drop(old);
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let ticket = demand.begin_open_publication(pending.clone()).unwrap();
        publish_target_open_lkg(&mut storage.lock().unwrap(), &pending);
        ticket.commit();
        let epochs = BTreeMap::from([(
            pending.clone(),
            f.registry.dirty_state().unwrap().open_epochs[&pending]
                .keys()
                .copied()
                .collect(),
        )]);
        window_summary::size_next_selector(200 << 20, move || {
            assert!(previous.upgrade().is_none())
        });
        let new = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &f.routes.open_runtime(),
            cancellation: None,
            isolate: true,
        }
        .refresh(
            &storage,
            LocalRefresh::Open(std::slice::from_ref(&pending), Some(&epochs)),
            None,
        )
        .unwrap();
        assert!(new.is_ready(&pending) && new.local().unwrap().window.cache.contains_key(&pending));
        assert!(new.resident_estimated_bytes() >= 400 << 20);
        assert!(f.registry.dirty_state().unwrap().open_epochs.is_empty());
        assert_eq!(f.metrics().term_builds_started, 0);
        assert!(f.metrics().peak_estimated_bytes <= PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
    }

    #[test]
    fn automatic_recovery_never_bypasses_an_external_committed_ticket() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let key = product_target_keys(&terms[1]).remove(0);
        let (sql, original) = corrupt_section(&f, &key);
        fail_foreground_target(&f, &terms[1], &key);
        let epoch = f.registry.mark_full_dirty(Some(key.clone())).unwrap();
        let (sender, _rx) = mpsc::unbounded_channel();
        f.registry.commit_full_dirty(epoch, &sender).unwrap();
        let check = || {
            f.registry.query_directory(
                Some(std::slice::from_ref(&key)),
                PreparedRead::CatalogAndOpen,
                Duration::ZERO,
                Some(&terms[1]),
            )
        };
        assert!(matches!(
            check(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        sql.execute(
            "UPDATE catalog_sections SET canonical_facts_json=?1 WHERE target_id=?2",
            params![original, target_id(&key)],
        )
        .unwrap();
        f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert_eq!(
            f.registry
                .dirty_state()
                .unwrap()
                .full_epochs
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [epoch]
        );
        assert!(matches!(
            check(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
    }

    #[test]
    fn two_fitting_directories_charge_their_unique_bytes_and_share_cached_discovery_content() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let base = f.registry.snapshot().unwrap();
        let padded = || {
            let mut s = base.local().unwrap().clone();
            let window = Arc::make_mut(&mut s.window);
            Arc::make_mut(&mut window.payload);
            window.finish().unwrap();
            window.bytes += 240 << 20;
            s.resident_estimated_bytes = s.without_term().unwrap().resident_estimated_bytes;
            s
        };
        let old = f
            .registry
            .publish_if_unchanged(
                Some(base.generation()),
                PreparedServingSnapshot::local_snapshot(padded()),
            )
            .unwrap();
        let next = padded();
        drop(base);
        let per_content: u64 = next.window.cache.values().map(|c| c.bytes).sum();
        assert!(per_content > 0);
        for (k, c) in next.window.cache.iter() {
            assert!(Arc::ptr_eq(
                &c.content,
                &old.local().unwrap().window.cache[k].content
            ));
        }
        let expected = old.resident_estimated_bytes() + next.resident_estimated_bytes
            - next.ranking.bytes()
            - per_content
            - next.window.cache.map_bytes();
        let pin = old.clone();
        let published = f
            .registry
            .stage_directory(
                Some(old),
                next,
                None,
                None,
                LocalInstall {
                    retry_overlap: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            live_resident_peak([pin.as_ref(), published.as_ref()].into_iter()),
            expected
        );
        assert_eq!(f.metrics().peak_estimated_bytes, expected);
    }

    #[test]
    fn unique_pinned_directory_is_charged_before_normalizing_the_third_large_campus() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 40 << 20);
        let base = f.registry.snapshot().unwrap();
        let mut inflated = base.local().unwrap().clone();
        Arc::make_mut(&mut inflated.window).bytes += 40 << 20;
        inflated.resident_estimated_bytes += 40 << 20;
        let pin = f
            .registry
            .publish_if_unchanged(
                Some(base.generation()),
                PreparedServingSnapshot::local_snapshot(inflated),
            )
            .unwrap();
        f.registry
            .publish_if_unchanged(
                Some(&pin),
                PreparedServingSnapshot::local_snapshot(base.local().unwrap().clone()),
            )
            .unwrap();
        NORMALIZED_TARGETS.with(|v| v.borrow_mut().clear());
        assert!(matches!(
            f.select(&term, Duration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        NORMALIZED_TARGETS
            .with(|v| assert_eq!(v.borrow().as_slice(), &product_target_keys(&term)[..2]));
        assert_eq!(f.metrics().budget_rejections, 0);
        drop(pin);
        drop(base);
        assert_eq!(
            f.select(&term, Duration::ZERO).unwrap().resident_term(),
            Some(&term)
        );
    }

    #[test]
    fn scoped_catalog_publish_survives_disjoint_open_commit_and_leaves_its_receipt_pending() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        let active = product_target_keys(&terms[0]).remove(0);
        let other = product_target_keys(&terms[1]).remove(0);
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let ticket = demand.begin_target_publication(active.clone()).unwrap();
        let db = f.routes.storage();
        publish_target_catalog(&mut db.lock().unwrap(), &active, 11);
        publish_target_open_lkg(&mut db.lock().unwrap(), &active);
        ticket.commit();
        let once = AtomicBool::new(false);
        let runtime =
            SharedRuntimeContext::new(f.runtime.counter_audience(), fixture_now as Clock, || {
                if !once.swap(true, Ordering::Relaxed) {
                    let t = demand.begin_open_publication(other.clone()).unwrap();
                    record_target_open_failure(&mut db.lock().unwrap(), &other);
                    t.commit_without_readiness_change();
                }
                Ok(f.runtime.refresh_policy().unwrap())
            });
        let next = full_worker_pass(&f, &runtime).unwrap();
        assert_eq!(
            next.entry(&active).unwrap().catalog.content_version.get(),
            2
        );
        let dirty = f.registry.dirty_state().unwrap();
        assert!(dirty.full_epochs.is_empty() && dirty.open_epochs.contains_key(&other));
        let generation = dirty.worker_generation;
        let epochs = BTreeMap::from([(
            other.clone(),
            dirty.open_epochs[&other].keys().copied().collect(),
        )]);
        drop(dirty);
        let updated = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &f.routes.open_runtime(),
            cancellation: None,
            isolate: true,
        }
        .refresh(
            &db,
            LocalRefresh::Open(std::slice::from_ref(&other), Some(&epochs)),
            Some(WorkerBuild {
                generation,
                full_epochs: None,
            }),
        )
        .unwrap();
        assert!(
            updated.local().unwrap().window.open[&other]
                .failure
                .is_some()
        );
        assert!(f.registry.dirty_state().unwrap().open_epochs.is_empty());
    }

    #[test]
    fn dictionary_reserves_a_16_mib_instructor_before_allocating_owned_text() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let key = product_target_keys(&term).remove(0);
        let binding = f.select(&term, Duration::ZERO).unwrap();
        let mut catalog = (*binding.entry(&key).unwrap().catalog).clone();
        let mut name = "x".repeat(16 << 20);
        name.push_str("   Lecturer");
        catalog.sections[0].instructors =
            bcsp_contracts::CatalogFieldKnowledge::present(vec![name]);
        let bytes = serialized_bytes(&catalog).unwrap();
        let mut dir = binding.local().unwrap().without_term().unwrap();
        let room = 8u64 << 20;
        let pad = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET
            - dir.resident_estimated_bytes
            - 4 * bytes
            - room;
        Arc::make_mut(&mut dir.window).bytes += pad;
        let dir = dir.without_term().unwrap();
        let budget = BuildBudget::new(&LocalAllocations::default(), &dir, None);
        dictionary::DICTIONARY_TEXT_ALLOC.set(0);
        let result = dictionary::build(&catalog, BTreeSet::new(), None, |d| {
            budget.catalog(&key, bytes, None, d, None)
        });
        assert!(matches!(
            result,
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        assert!(dictionary::DICTIONARY_TEXT_ALLOC.get() < 1024);
    }

    #[test]
    fn streamed_dictionary_matches_case_folding_whitespace_and_longest_labels() {
        let t = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&t), 0);
        let key = product_target_keys(&t).remove(0);
        let binding = f.select(&t, Duration::ZERO).unwrap();
        let mut catalog = (*binding.entry(&key).unwrap().catalog).clone();
        let names = [
            "  ÁΣ   X ",
            "áς x",
            "AΣ.A",
            "AΣ.4",
            " AΣ'Α ",
            "İß",
            "ąΣ",
            "\tName  Name",
        ];
        catalog.sections[0].instructors = bcsp_contracts::CatalogFieldKnowledge::present(
            names.iter().map(|s| s.to_string()).collect(),
        );
        let terms = ["ΓΣ", "γς", "İ"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        let expected = build_prepared_dictionary(&catalog, terms.clone(), None).unwrap();
        let (new, bytes) = dictionary::build(&catalog, terms, None, |_| Ok(())).unwrap();
        assert_eq!(new.options, expected.options);
        assert_eq!(new.dynamic_values, expected.dynamic_values);
        assert_eq!(
            bytes,
            prepared_dictionary_estimated_bytes(&new).unwrap()
                + dictionary::field_storage_bytes() as u64
        );
    }

    #[test]
    fn component_reservations_cover_the_materialized_query_components() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let binding = f.select(&terms[0], Duration::ZERO).unwrap();
        let r = binding.local().unwrap().resident.as_ref().unwrap();
        assert_eq!(
            corpus_reservation(&r.term, &r.foundation.catalogs, IndexSize::Exact),
            r.foundation
                .corpus
                .as_ref()
                .unwrap()
                .index_estimated_bytes()
        );
        for (key, e) in &r.foundation.catalogs {
            assert_eq!(
                prepared_dictionary_estimated_bytes(&e.dictionary).unwrap()
                    + dictionary::field_storage_bytes() as u64,
                e.dictionary_estimated_bytes
            );
            assert_eq!(
                overlay_reservation(&e.catalog, IndexSize::Exact),
                r.open[key].execution_bytes
            );
        }
    }

    #[test]
    fn changing_an_open_attempt_cannot_substitute_for_open_projection_verification() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let bad = product_target_keys(&terms[1]).remove(0);
        let db = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        let set = |time: &str| {
            db.execute("UPDATE open_pull_attempts SET completed_at=?1 WHERE attempt_id=(SELECT lkg_attempt_id FROM open_batch_state WHERE target_id=?2)",params![time,target_id(&bad)]).unwrap()
        };
        set("9999-12-31T23:59:58Z");
        assert_eq!(
            search_term(&f, &terms[1], Some(bad.campus().as_str())).status(),
            503
        );
        let failed = f.registry.snapshot_for_rebuild().unwrap();
        let stamp = &failed.local().unwrap().window.heavy_failures[&bad];
        assert!(stamp.open.is_some() && stamp.catalog.is_none());
        drop(failed);
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        record_target_open_failure(&mut f.routes.storage().lock().unwrap(), &bad);
        assert!(!f.publish_fresh_directory().is_ready(&bad));
        assert!(
            !f.routes
                .rebuild_prepared_serving_snapshot()
                .unwrap()
                .is_ready(&bad)
        );
        set(FIXTURE_NOW_RFC3339);
        let repaired = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(repaired.is_ready(&bad) && !repaired.is_resident(&bad));
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
    }

    #[test]
    fn escaped_catalog_size_matches_the_full_wire_projection_and_preserves_row_order() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let key = product_target_keys(&term).remove(0);
        let access = f.routes.storage();
        let mut db = access.lock().unwrap();
        let courses: Vec<_> = (0..2).map(|v| {
            let sections: Vec<_> = (0..2).map(|s|serde_json::json!({
                "index": format!("{}",10001 + 2*v+s), "number":format!("0{}",s+1),
                "campusCode":key.campus(), "meetingTimes":[{"meetingDay":"M"},{"meetingDay":"W"}]
            })).collect();
            serde_json::json!({"courseString":"01:198:111","campusCode":key.campus(),
                "title":format!("Course {v}"),"preReqNotes":"\\\n\t\u{0001}\"".repeat(127),"sections":sections})
        }).collect();
        publish_catalog_body(&mut db, &key, serde_json::to_vec(&courses).unwrap());
        let raw = db.published_catalog_snapshot(&key).unwrap().unwrap();
        let original = raw.clone();
        let expected = serialized_bytes(&to_normalized_catalog_v1(&raw).unwrap()).unwrap();
        assert_eq!(raw.snapshot.course_groups.len(), 1);
        assert_eq!(raw.snapshot.course_variants.len(), 2);
        assert_eq!(raw.snapshot.sections.len(), 4);
        assert_eq!(raw.snapshot.occurrences.len(), 8);
        assert!(catalog_json_upper(&raw).unwrap() >= expected);
        let checks = std::cell::Cell::new(0);
        assert_eq!(
            catalog_json_exact(&raw, None, &|n| {
                checks.set(checks.get() + 1);
                ensure_prepared_resident_budget(
                    (PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - expected).saturating_add(n),
                )
            })
            .unwrap(),
            expected
        );
        assert!(checks.get() >= 2 + 4 + 8);
        assert_eq!(original, raw);
        assert!(
            catalog_json_exact(&raw, None, &|n| ensure_prepared_resident_budget(
                PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - expected / 2 + n
            ))
            .is_err()
        );
        assert_eq!(original, raw);
        let mut empty = raw;
        empty.snapshot = Default::default();
        empty.publication.counts = empty.snapshot.counts();
        let header = serialized_bytes(&to_normalized_catalog_v1(&empty).unwrap()).unwrap();
        assert!(matches!(
            catalog_json_exact(&empty, None, &|n| {
                assert_eq!(n, header);
                Err(PreparedServingError::LiveGenerationOverlap)
            }),
            Err(PreparedServingError::LiveGenerationOverlap)
        ));
    }

    #[test]
    fn exact_catalog_sizing_counts_surviving_structured_and_occurrence_fields() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(&[], 0);
        let storage = f.routes.storage();
        let key = product_target_keys(&term).remove(0);
        let escaped = "\\\"\n\t".repeat(127);
        for malformed in [false, true] {
            let mut section = serde_json::json!({
                "index":"10001","number":"01","campusCode":key.campus(),
                "specialPermissionAddCodeDescription":escaped,"specialPermissionDropCodeDescription":escaped,
                "comments":["  memo  ",{"code":"X","description":escaped},{"code":"X","description":escaped}],
                "commentsText":"discarded","crossListedSections":[{"code":" 11 "},"11","22"],"crossListedSectionsText":"discarded",
                "instructors":[{"name":escaped},{"name":escaped}],"majors":[{"code":"1","isMajorCode":true,"isUnitCode":false},
                {"code":"2","isMajorCode":false,"isUnitCode":true}],"minors":["1",{"code":"1"}],"honorPrograms":["H"],
                "unitMajors":[{"unitCode":" u ","majorCode":escaped},{"unitCode":"u","majorCode":escaped}],
                "meetingTimes":[{"meetingDay":"MTH","startTimeMilitary":"0900","endTimeMilitary":"1100",
                    "meetingModeCode":"LEC","meetingModeDesc":"Lecture","campusLocation":"NB",
                    "campusName":escaped,"buildingCode":escaped,"roomNumber":escaped},
                    {"meetingDay":null,"startTimeMilitary":"","endTimeMilitary":""}]
            });
            if malformed {
                for field in [
                    "comments",
                    "majors",
                    "minors",
                    "unitMajors",
                    "crossListedSections",
                    "honorPrograms",
                ] {
                    section[field] = serde_json::json!([null]);
                }
                section["instructors"] = serde_json::json!([{"name":""}]);
            }
            let course = serde_json::json!({"campusCode":key.campus(),"courseString":"01:198:111",
                "subject":"198","title":"Sizing","school":{"code":"01"},"creditsObject":{"code":"3"},
                "coreCodes":["A",{"code":"A","description":escaped}],"campusLocations":[{"code":"NB"}],
                "sections":[section]});
            publish_catalog_body(
                &mut storage.lock().unwrap(),
                &key,
                serde_json::to_vec(&[course]).unwrap(),
            );
            let raw = storage
                .lock()
                .unwrap()
                .published_catalog_snapshot(&key)
                .unwrap()
                .unwrap();
            let actual = serialized_bytes(&to_normalized_catalog_v1(&raw).unwrap()).unwrap();
            assert_eq!(
                catalog_json_exact(&raw, None, &|n| {
                    assert!(n <= actual);
                    Ok(())
                })
                .unwrap(),
                actual
            );
        }
    }

    #[test]
    fn escaped_notes_reject_before_the_third_normalized_catalog_with_a_directory_pin() {
        for field in [
            "preReqNotes",
            "unitNotes",
            "specialPermissionAddCodeDescription",
        ] {
            let term = nine_target_terms().remove(0);
            let f = Fixture::new(&[], 0);
            let storage = f.routes.storage();
            let keys = product_target_keys(&term);
            {
                let mut db = storage.lock().unwrap();
                publish_selector_discovery(&mut db, std::slice::from_ref(&term), &keys);
                for key in &keys {
                    publish_catalog_with_text(&mut db, key, field, "\\".repeat(20 << 20));
                    publish_target_open_lkg(&mut db, key);
                }
            }
            let base = f.routes.rebuild_prepared_serving_snapshot().unwrap();
            let mut old = base.local().unwrap().clone();
            Arc::make_mut(&mut old.window).bytes += 40 << 20;
            old.resident_estimated_bytes += 40 << 20;
            let pin = f
                .registry
                .publish_if_unchanged(Some(&base), PreparedServingSnapshot::local_snapshot(old))
                .unwrap();
            f.registry
                .publish_if_unchanged(
                    Some(&pin),
                    PreparedServingSnapshot::local_snapshot(base.local().unwrap().clone()),
                )
                .unwrap();
            NORMALIZED_TARGETS.with(|v| v.borrow_mut().clear());
            EXACT_SIZING.with(|v| v.borrow_mut().clear());
            assert!(matches!(
                f.select(&term, Duration::ZERO),
                Err(PreparedServingError::SnapshotRebuilding)
            ));
            NORMALIZED_TARGETS.with(|v| assert_eq!(v.borrow().as_slice(), &keys[..2]));
            EXACT_SIZING.with(|v| assert!(!v.borrow().contains(&keys[2])));
            assert_eq!(f.metrics().budget_rejections, 0);
            drop(pin);
            drop(base);
            assert_eq!(
                f.select(&term, Duration::ZERO).unwrap().resident_term(),
                Some(&term)
            );
        }
    }

    #[test]
    fn a_superseded_ranking_is_retryable_until_the_old_directory_is_released() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 256 << 10);
        let first = f.select(&term, Duration::ZERO).unwrap();
        let base = first.local().unwrap();
        let dir_bytes = base.without_term().unwrap().resident_estimated_bytes;
        let term_bytes = base.resident_estimated_bytes - dir_bytes;
        let mut dormant = base.without_term().unwrap();
        dormant.fts = None;
        let mut evidence = RankingEvidence {
            targets: base.window.source.targets.clone(),
            signatures: None,
        };
        evidence
            .targets
            .values_mut()
            .find_map(|g| g.accepted_semantic_sha256.as_mut())
            .unwrap()
            .reserve_exact((term_bytes / 2) as usize);
        dormant.ranking.evidence = Arc::new(evidence);
        let slack = term_bytes / 4;
        let window = Arc::make_mut(&mut dormant.window);
        window.bytes +=
            PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - base.resident_estimated_bytes - slack;
        let mut new_evidence = dormant.without_term().unwrap();
        new_evidence.ranking = base.ranking.clone();
        let new_evidence = new_evidence.without_term().unwrap();
        let old_evidence = dormant.without_term().unwrap();
        assert!(Arc::ptr_eq(&old_evidence.window, &new_evidence.window));
        assert!(old_evidence.fts.is_none() && new_evidence.fts.is_none());
        assert!(old_evidence.can_reduce_overlap(&new_evidence));
        let mut proposed =
            BuildBudget::new(&f.registry.allocations, &new_evidence, Some(&old_evidence));
        assert!(matches!(
            proposed.charge(|_| term_bytes),
            Err(PreparedServingError::TermDrainRequired)
        ));
        drop(proposed);
        let clean = base.without_term().unwrap();
        let old_dir = f
            .registry
            .publish_if_unchanged(
                Some(first.generation()),
                PreparedServingSnapshot::local_snapshot(clean),
            )
            .unwrap();
        drop(first);
        let old = f
            .registry
            .publish_if_unchanged(
                Some(&old_dir),
                PreparedServingSnapshot::local_snapshot(dormant.without_term().unwrap()),
            )
            .unwrap();
        drop(old_dir);
        assert!(matches!(
            f.select(&term, Duration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        let staged = f.registry.snapshot_for_rebuild().unwrap();
        assert!(staged.local().unwrap().fts.is_some());
        assert!(!Arc::ptr_eq(
            &staged.local().unwrap().ranking.evidence,
            &old.local().unwrap().ranking.evidence
        ));
        assert!(f.registry.dirty_state().unwrap().capacity.is_empty());
        drop(staged);
        drop(old);
        assert_eq!(
            f.select(&term, Duration::ZERO).unwrap().resident_term(),
            Some(&term)
        );
        assert_eq!(f.metrics().budget_rejections, 0);
    }

    #[test]
    fn near_limit_term_fits_beside_its_shared_directory_in_foreground_and_worker() {
        let term = nine_target_terms().remove(0);
        for worker in [false, true] {
            let f = Fixture::new(std::slice::from_ref(&term), 128 << 10);
            let initial = f.select(&term, Duration::ZERO).unwrap();
            let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
            drop(initial);
            let original = f.routes.rebuild_prepared_serving_snapshot().unwrap();
            let extra =
                PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - original.resident_estimated_bytes() - 64;
            let dir = f
                .registry
                .publish_if_unchanged(
                    Some(&original),
                    PreparedServingSnapshot::local_snapshot(
                        original.local().unwrap().without_term().unwrap(),
                    ),
                )
                .unwrap();
            drop(original);
            let mut padded = dir.local().unwrap().clone();
            Arc::make_mut(&mut padded.window).bytes += extra;
            padded.resident_estimated_bytes += extra;
            f.registry
                .install_snapshot(
                    Some(&dir),
                    PreparedServingSnapshot::local_snapshot(padded),
                    None,
                    None,
                    LocalInstall {
                        defer_term: worker.then_some(&term),
                        needs_restore: worker,
                        verified_directory: worker,
                        ..Default::default()
                    },
                )
                .unwrap();
            drop(dir);
            if worker {
                demand
                    .begin_target_publication(product_target_keys(&term).remove(0))
                    .unwrap()
                    .commit();
            } else {
                let pinned = f.registry.snapshot_for_rebuild().unwrap();
                assert!(matches!(
                    f.select(&term, Duration::ZERO),
                    Err(PreparedServingError::SnapshotRebuilding)
                ));
                assert!(f.registry.dirty_state().unwrap().capacity.is_empty());
                assert_eq!(f.metrics().budget_rejections, 0);
                assert!(Arc::ptr_eq(
                    &pinned,
                    &f.registry.snapshot_for_rebuild().unwrap()
                ));
                let outer = Arc::downgrade(&pinned);
                let SnapshotData::Local(inner) = &pinned.0 else {
                    unreachable!()
                };
                let inner = Arc::downgrade(inner);
                drop(pinned);
                assert_eq!(outer.strong_count(), 1);
                assert_eq!(inner.strong_count(), 1);
                assert_eq!(Arc::weak_count(&outer.upgrade().unwrap()), 2);
                assert_eq!(Arc::weak_count(&inner.upgrade().unwrap()), 2);
                {
                    let mut dirty = f.registry.dirty_state().unwrap();
                    let mut current = f.registry.current.write().unwrap();
                    assert!(matches!(
                        f.registry
                            .allocations
                            .take_exclusive_local(&mut current, &mut dirty),
                        Err(PreparedServingError::LiveGenerationOverlap)
                    ));
                    assert!(Arc::ptr_eq(
                        current.as_ref().unwrap(),
                        &outer.upgrade().unwrap()
                    ));
                    assert_eq!(Arc::weak_count(&inner.upgrade().unwrap()), 2);
                }
                drop(inner);
                assert!(matches!(
                    f.select(&term, Duration::ZERO),
                    Err(PreparedServingError::SnapshotRebuilding)
                ));
                let pin = outer.upgrade().unwrap();
                let SnapshotData::Local(inner) = &pin.0 else {
                    unreachable!()
                };
                let inner = Arc::downgrade(inner);
                drop(pin);
                drop(outer);
                assert!(matches!(
                    f.select(&term, Duration::ZERO),
                    Err(PreparedServingError::SnapshotRebuilding)
                ));
                drop(inner);
            }

            let result = if worker {
                full_worker_pass(&f, &f.runtime).unwrap()
            } else {
                f.select(&term, Duration::ZERO)
                    .unwrap()
                    .generation()
                    .clone()
            };
            assert_eq!(result.resident_term(), Some(&term));
            assert_eq!(
                result.resident_estimated_bytes(),
                PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET - 64
            );
            assert_eq!(f.metrics().budget_rejections, 0);
        }
    }

    #[test]
    fn foreground_refreshes_a_repaired_state_row_before_implicit_selection() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let key = product_target_keys(&terms[1]).remove(0);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        let id = target_id(&key);
        let lkg: String = sql
            .query_row(
                "SELECT lkg_attempt_id FROM open_batch_state WHERE target_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        sql.execute(
            "UPDATE open_batch_state SET lkg_attempt_id='invalid' WHERE target_id=?1",
            [&id],
        )
        .unwrap();
        let broken = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(!broken.source().targets.contains_key(&key));
        assert!(broken.unavailable_targets().contains(&key));
        drop(broken);
        sql.execute(
            "UPDATE open_batch_state SET lkg_attempt_id=?1 WHERE target_id=?2",
            params![lkg, id],
        )
        .unwrap();
        let response = search_term(&f, &terms[1], None);
        assert_eq!(
            response.status(),
            200,
            "{}",
            String::from_utf8_lossy(response.body())
        );
        assert!(f.registry.snapshot().unwrap().is_resident(&key));
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
    }

    #[test]
    fn neutral_validation_repairs_a_resident_terms_directory_without_expanding_the_term() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let nk = TermCampusKey::try_new(term.as_str(), "NK").unwrap();
        let nb = TermCampusKey::try_new(term.as_str(), "NB").unwrap();
        let db = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        let id = target_id(&nk);
        let lkg: String = db
            .query_row(
                "SELECT lkg_attempt_id FROM open_batch_state WHERE target_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        db.execute(
            "UPDATE open_batch_state SET lkg_attempt_id='damaged' WHERE target_id=?1",
            [&id],
        )
        .unwrap();
        drop(f.routes.rebuild_prepared_serving_snapshot().unwrap());
        assert_eq!(search_term(&f, &term, Some("NB")).status(), 200);
        let old = f.registry.snapshot_for_rebuild().unwrap();
        assert!(old.is_resident(&nb) && !old.is_resident(&nk));
        let started = f.metrics().term_builds_started;
        db.execute(
            "UPDATE open_batch_state SET lkg_attempt_id=?1 WHERE target_id=?2",
            params![lkg, id],
        )
        .unwrap();
        let mut input = FilterValuesInputV1::for_term(term.clone());
        input.campuses = vec![nk.campus().clone()];
        let request = DynamicFilterValidationRequestV3::new(FilterRequestV1::new(
            NormalizedFilterValuesV1::try_new(input).unwrap(),
        ));
        let response = f.post(crate::PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH, request);
        assert_eq!(
            response.status(),
            200,
            "{}",
            String::from_utf8_lossy(response.body())
        );
        let next = f.registry.snapshot_for_rebuild().unwrap();
        assert!(next.is_ready(&nk) && !next.is_resident(&nk) && next.is_resident(&nb));
        assert!(Arc::ptr_eq(
            &old.entry(&nb).unwrap().catalog,
            &next.entry(&nb).unwrap().catalog
        ));
        assert_eq!(started, f.metrics().term_builds_started);
        assert_eq!(search_term(&f, &term, Some("NK")).status(), 200);
        assert!(f.registry.snapshot_for_rebuild().unwrap().is_resident(&nk));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deferred_catalog_receipt_retries_its_new_source_after_the_old_term_pin_drops() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let key = product_target_keys(&terms[1]).remove(0);
        let (_db, _original) = corrupt_section(&f, &key);
        fail_foreground_target(&f, &terms[1], &key);
        let old = f
            .select(&terms[0], Duration::ZERO)
            .unwrap()
            .generation()
            .clone();
        let storage = f.routes.storage();
        let worker = PreparedServingRebuildRuntime::spawn_with_clock(
            storage.clone(),
            FixedRefreshPolicyProvider::new(f.runtime.refresh_policy().unwrap()),
            f.runtime.counter_audience(),
            f.routes.open_runtime(),
            f.registry.clone(),
            fixture_now,
        );
        let receipt = worker
            .demand()
            .begin_target_publication(key.clone())
            .unwrap();
        publish_target_catalog(&mut storage.lock().unwrap(), &key, 23);
        publish_target_open_lkg(&mut storage.lock().unwrap(), &key);
        receipt.commit();
        until(|| {
            f.registry
                .snapshot_for_rebuild()
                .unwrap()
                .resident_term()
                .is_none()
        });
        tokio::time::sleep(PREPARED_REQUEST_ADMISSION_WAIT + Duration::from_millis(150)).await;
        let directory = f.registry.snapshot_for_rebuild().unwrap();
        assert_eq!(directory.source().targets[&key].catalog_content_version, 2);
        assert!(
            !directory
                .local()
                .unwrap()
                .window
                .verified_heavy_failure(&key)
        );
        assert!(
            f.registry
                .dirty_state()
                .unwrap()
                .full_epochs
                .values()
                .any(|t| !t.automatic && t.scope == CatalogScope::Target(key.clone()))
        );
        drop(directory);
        drop(old);
        let verified = f.registry.snapshot_within(Duration::from_secs(8)).unwrap();
        assert!(verified.is_ready(&key));
        assert!(f.registry.dirty_state().unwrap().full_epochs.is_empty());
        worker.shutdown().await;
    }

    #[test]
    fn oversized_recovery_probe_keeps_its_gate_and_publishes_a_healthy_receipt() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms, 0);
        let storage = f.routes.storage();
        let bad = product_target_keys(&terms[1]).remove(0);
        let healthy = product_target_keys(&terms[2]).remove(0);
        drop(f.select(bad.term(), Duration::ZERO).unwrap());
        drop(f.publish_fresh_directory());
        let (_sql, _raw) = corrupt_section(&f, &bad);
        fail_foreground_target(&f, &terms[1], &bad);
        let original = f.registry.snapshot_for_rebuild().unwrap();
        let mut directory = original.local().unwrap().without_term().unwrap();
        let window = Arc::make_mut(&mut directory.window);
        let c = Arc::make_mut(&mut window.payload)
            .cache
            .get_mut(&product_target_keys(&terms[0])[0])
            .unwrap();
        c.content = Arc::new(c.content.as_ref().clone());
        c.bytes += 480 << 20;
        window.finish().unwrap();
        let directory = directory.without_term().unwrap();
        f.registry
            .publish_if_unchanged(
                Some(&original),
                PreparedServingSnapshot::local_snapshot(directory),
            )
            .unwrap();
        drop(original);
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        for (key, len) in [(&bad, 9 << 20), (&healthy, 32)] {
            let receipt = demand.begin_target_publication(key.clone()).unwrap();
            publish_target_catalog(&mut storage.lock().unwrap(), key, len);
            publish_target_open_lkg(&mut storage.lock().unwrap(), key);
            receipt.commit();
        }
        let next = full_worker_pass(&f, &f.runtime).unwrap();
        assert!(next.is_ready(&healthy) && !next.is_ready(&bad));
        assert_eq!(next.source().targets[&healthy].catalog_content_version, 2);
        {
            let dirty = f.registry.dirty_state().unwrap();
            assert!(
                dirty
                    .full_epochs
                    .values()
                    .all(|t| t.scope == CatalogScope::HeavyTarget(bad.clone())
                        && t.parked(&next, &dirty))
            );
            assert!(
                dirty
                    .check_capacity(next.local().unwrap(), bad.term())
                    .is_err()
            );
        }
        let rejected = f.metrics().budget_rejections;
        assert_eq!(rejected, 1);
        let started = f.metrics().term_builds_started;
        let mut neutral = FilterValuesInputV1::for_term(bad.term().clone());
        neutral.campuses = vec![bad.campus().clone()];
        let filters = NormalizedFilterValuesV1::try_new(neutral.clone()).unwrap();
        let stamp = f
            .registry
            .active_read_within(bad.term(), Duration::ZERO)
            .unwrap();
        let target = stamp.target(&bad).unwrap();
        assert!(target.prepared_ready && !target.unavailable && !target.fts_failed);
        assert!(f.registry.active_read_matches(&stamp).unwrap());
        let checks = storage
            .lock()
            .unwrap()
            .with_catalog_read(|read| {
                crate::check_filter_scopes(read, &stamp, fixture_now(), &[&filters])
            })
            .unwrap();
        assert_eq!(checks, [crate::FilterScopeCheck::Values(Vec::new())]);
        let response = f.post(
            crate::PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
            DynamicFilterValidationRequestV3::new(FilterRequestV1::new(
                NormalizedFilterValuesV1::try_new(neutral).unwrap(),
            )),
        );
        assert_eq!(
            response.status(),
            200,
            "{}",
            String::from_utf8_lossy(response.body())
        );
        let body: bcsp_contracts::HttpSuccessEnvelope<
            bcsp_contracts::DynamicFilterValidationResponseV3,
        > = serde_json::from_slice(response.body()).unwrap();
        assert!(body.data().invalid_values.is_empty());
        assert_eq!(
            body.data().target_versions,
            [bcsp_contracts::FilterOptionTargetVersionV2 {
                target: bad.clone(),
                content_version: 2u64.try_into().unwrap(),
            }]
        );
        assert_eq!(f.metrics().term_builds_started, started);
        NORMALIZED_TARGETS.with(|v| v.borrow_mut().clear());
        full_worker_pass(&f, &f.runtime).unwrap();
        assert_eq!(f.metrics().budget_rejections, rejected);
        NORMALIZED_TARGETS.with(|v| assert!(!v.borrow().contains(&bad)));
        drop(next);
        assert_eq!(
            f.post(
                crate::PRODUCT_CATALOG_DISCOVERY_PATH,
                CatalogDiscoveryRequestV1::new()
            )
            .status(),
            200
        );
        let mut input = FilterValuesInputV1::for_term(healthy.term().clone());
        input.campuses = vec![healthy.campus().clone()];
        input.text = Some("algorithms".try_into().unwrap());
        let search = bcsp_contracts::CourseQueryRequestV1 {
            filters: FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap()),
            page: Default::default(),
            sort: Default::default(),
        };
        let response = f.post(crate::PRODUCT_COURSE_SEARCH_PATH, search);
        assert_eq!(
            response.status(),
            200,
            "{}",
            String::from_utf8_lossy(response.body())
        );
        let pin = f.registry.snapshot_for_rebuild().unwrap();
        assert!(pin.is_resident(&healthy));
        let same_term = product_target_keys(healthy.term()).remove(1);
        let receipt = demand.begin_target_publication(same_term.clone()).unwrap();
        publish_target_catalog(&mut storage.lock().unwrap(), &same_term, 7);
        publish_target_open_lkg(&mut storage.lock().unwrap(), &same_term);
        receipt.commit();
        let refreshed = full_worker_pass(&f, &f.runtime).unwrap();
        assert_eq!(f.metrics().budget_rejections, rejected);
        assert_eq!(refreshed.resident_term(), Some(healthy.term()));
        assert!(Arc::ptr_eq(
            &pin.local().unwrap().resident.as_ref().unwrap().lease,
            &refreshed.local().unwrap().resident.as_ref().unwrap().lease
        ));
        assert!(refreshed.is_resident(&healthy));
        assert_eq!(
            refreshed
                .entry(&same_term)
                .unwrap()
                .catalog
                .content_version
                .get(),
            2
        );
        assert!(
            f.registry
                .dirty_state()
                .unwrap()
                .full_epochs
                .values()
                .all(|t| t.scope == CatalogScope::HeavyTarget(bad.clone()))
        );
    }

    #[test]
    fn masked_probe_capacity_and_transient_overlap_both_allow_other_directory_changes() {
        let terms = nine_target_terms();
        for intrinsic in [false, true] {
            let f = Fixture::new(&terms[..2], 0);
            let storage = f.routes.storage();
            let bad = product_target_keys(&terms[1]).remove(0);
            publish_target_catalog(&mut storage.lock().unwrap(), &bad, 6 << 20);
            publish_target_open_lkg(&mut storage.lock().unwrap(), &bad);
            f.routes.rebuild_prepared_serving_snapshot().unwrap();
            let (sql, original) = corrupt_section(&f, &bad);
            fail_foreground_target(&f, &terms[1], &bad);
            let prior = f.registry.snapshot_for_rebuild().unwrap();
            let plain = prior.local().unwrap().without_term().unwrap();
            let current = f
                .registry
                .publish_if_unchanged(
                    Some(&prior),
                    PreparedServingSnapshot::local_snapshot(plain.clone()),
                )
                .unwrap();
            drop(prior);
            let mut padded = plain.clone();
            let w = Arc::make_mut(&mut padded.window);
            let content = Arc::make_mut(&mut w.payload)
                .cache
                .get_mut(&product_target_keys(&terms[0])[1])
                .unwrap();
            content.content = Arc::new(content.content.as_ref().clone());
            content.bytes += 495 << 20;
            w.finish().unwrap();
            let big = f
                .registry
                .publish_if_unchanged(
                    Some(&current),
                    PreparedServingSnapshot::local_snapshot(padded.without_term().unwrap()),
                )
                .unwrap();
            let pin = if intrinsic {
                drop(big);
                None
            } else {
                f.registry
                    .publish_if_unchanged(
                        Some(&big),
                        PreparedServingSnapshot::local_snapshot(plain),
                    )
                    .unwrap();
                Some(big)
            };
            drop(current);
            sql.execute(
                "UPDATE catalog_sections SET canonical_facts_json=?1 WHERE target_id=?2",
                params![original, target_id(&bad)],
            )
            .unwrap();
            let other = product_target_keys(&terms[0]).remove(0);
            publish_target_catalog(&mut storage.lock().unwrap(), &other, 0);
            let verified = f.routes.rebuild_prepared_serving_snapshot().unwrap();
            assert!(verified.is_ready(&other) && !verified.is_ready(&bad));
            assert_eq!(
                verified.source().targets[&other].last_published,
                storage
                    .lock()
                    .unwrap()
                    .target_state(&other)
                    .unwrap()
                    .unwrap()
                    .last_published_observation_id
            );
            if intrinsic {
                assert!(
                    f.registry
                        .dirty_state()
                        .unwrap()
                        .check_capacity(verified.local().unwrap(), bad.term())
                        .is_err()
                );
                let rejections = f.metrics().budget_rejections;
                assert_eq!(rejections, 1);
                drop(verified);
                f.routes.rebuild_prepared_serving_snapshot().unwrap();
                assert_eq!(f.metrics().budget_rejections, rejections);
            } else {
                assert_eq!(f.metrics().budget_rejections, 0);
                drop(verified);
                drop(pin);
                assert!(
                    f.routes
                        .rebuild_prepared_serving_snapshot()
                        .unwrap()
                        .is_ready(&bad)
                );
            }
        }
    }

    #[test]
    fn same_content_without_digest_is_isolated_during_republication_planning() {
        let term = nine_target_terms().remove(0);
        let f = Fixture::new(std::slice::from_ref(&term), 0);
        let storage = f.routes.storage();
        let nb = TermCampusKey::try_new(term.as_str(), "NB").unwrap();
        let nk = TermCampusKey::try_new(term.as_str(), "NK").unwrap();
        drop(f.select(&term, Duration::ZERO).unwrap());
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let a = demand.begin_target_publication(nb.clone()).unwrap();
        let b = demand.begin_target_publication(nk.clone()).unwrap();
        publish_target_catalog(&mut storage.lock().unwrap(), &nk, 0);
        publish_target_catalog(&mut storage.lock().unwrap(), &nb, 10);
        publish_target_open_lkg(&mut storage.lock().unwrap(), &nb);
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        assert_eq!(sql.execute("UPDATE catalog_refresh_observations SET source_content_sha256=NULL WHERE observation_id=(SELECT last_published_observation_id FROM catalog_targets WHERE target_id=?1)",[target_id(&nk)]).unwrap(),1);
        a.commit();
        b.commit();
        let new = full_worker_pass(&f, &f.runtime).unwrap();
        assert!(new.is_resident(&nb) && !new.is_ready(&nk));
        assert_eq!(new.entry(&nb).unwrap().catalog.content_version.get(), 2);
        assert!(
            f.registry
                .snapshot_for(Some(&[nb]), PreparedRead::Catalog, Duration::ZERO)
                .is_ok()
        );
    }

    #[test]
    fn ranking_verification_ignores_disjoint_open_metadata_and_isolates_catalog_damage() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let storage = f.routes.storage();
        let active = product_target_keys(&terms[0]).remove(0);
        let unloaded = product_target_keys(&terms[1]).remove(0);
        drop(f.select(active.term(), Duration::ZERO).unwrap());
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let db = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        db.execute(
            "UPDATE open_batch_state SET lkg_attempt_id='invalid' WHERE target_id=?1",
            [target_id(&unloaded)],
        )
        .unwrap();
        assert!(
            storage
                .lock()
                .unwrap()
                .complete_target_snapshot_state(&unloaded)
                .is_err()
        );
        for version in [2u64, 3] {
            if version == 3 {
                db.execute("UPDATE catalog_targets SET last_published_observation_id=NULL WHERE target_id=?1",[target_id(&unloaded)]).unwrap();
                assert!(storage.lock().unwrap().target_state(&unloaded).is_err());
            }
            let receipt = demand.begin_target_publication(active.clone()).unwrap();
            publish_target_catalog(&mut storage.lock().unwrap(), &active, version as usize);
            publish_target_open_lkg(&mut storage.lock().unwrap(), &active);
            receipt.commit();
            let new = full_worker_pass(&f, &f.runtime).unwrap();
            assert_eq!(
                new.entry(&active).unwrap().catalog.content_version.get(),
                version
            );
            assert!(new.is_resident(&active));
            assert_eq!(new.unavailable_targets().contains(&unloaded), version == 3);
            assert!(
                !f.registry
                    .dirty_state()
                    .unwrap()
                    .full_epochs
                    .values()
                    .any(|t| t.scope == CatalogScope::Target(active.clone()))
            );
        }
    }

    #[test]
    fn scoped_catalog_reuses_the_unloaded_entry_across_its_first_open() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let storage = f.routes.storage();
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        let a = product_target_keys(&terms[0]).remove(0);
        let b = product_target_keys(&terms[1]).remove(0);
        publish_target_catalog(&mut storage.lock().unwrap(), &b, 9);
        let old = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(!old.is_ready(&b));
        let before = old.local().unwrap().window.open[&b].clone();
        drop(old);
        let (demand, _finish) = super::super::tests::controlled_publications(&f.registry);
        let receipt = demand.begin_target_publication(a.clone()).unwrap();
        publish_target_catalog(&mut storage.lock().unwrap(), &a, 21);
        publish_target_open_lkg(&mut storage.lock().unwrap(), &a);
        receipt.commit();
        let other = b.clone();
        let db = storage.clone();
        window_summary::BEFORE_OPEN_READ.with(|hook| {
            *hook.borrow_mut() = Some((
                a.clone(),
                Box::new(move || {
                    let ticket = demand.begin_open_publication(other.clone()).unwrap();
                    publish_target_open_lkg(&mut db.lock().unwrap(), &other);
                    ticket.commit();
                }),
            ))
        });
        let result = full_worker_pass(&f, &f.runtime).unwrap();
        assert_eq!(result.entry(&a).unwrap().catalog.content_version.get(), 2);
        assert!(window_summary::BEFORE_OPEN_READ.with(|hook| hook.borrow().is_none()));
        assert_eq!(result.local().unwrap().window.open[&b], before);
        assert!(!result.is_ready(&b));
        assert!(
            storage
                .lock()
                .unwrap()
                .complete_target_snapshot_state(&b)
                .unwrap()
                .ready
        );
        let dirty = f.registry.dirty_state().unwrap();
        assert!(dirty.full_epochs.is_empty() && dirty.open_epochs.contains_key(&b));
    }

    #[test]
    fn a_large_pin_released_after_reservation_does_not_wait_on_a_small_pin() {
        let f = Fixture::new(&[], 0);
        let base = f.registry.snapshot().unwrap();
        let make = |bytes| {
            let mut s = base.local().unwrap().clone();
            Arc::make_mut(&mut s.window).bytes += bytes;
            s.resident_estimated_bytes += bytes;
            PreparedServingSnapshot::local_snapshot(s)
        };
        let big = f
            .registry
            .publish_if_unchanged(Some(base.generation()), make(200 << 20))
            .unwrap();
        let small = f
            .registry
            .publish_if_unchanged(Some(&big), make(1 << 20))
            .unwrap();
        let current = f
            .registry
            .publish_if_unchanged(Some(&small), make(0))
            .unwrap();
        let observed = f.registry.allocations.releases.load(Ordering::Acquire);
        let publish = || {
            f.registry.install_snapshot(
                Some(&current),
                make(350 << 20),
                None,
                None,
                LocalInstall {
                    retry_overlap: true,
                    ..Default::default()
                },
            )
        };
        assert!(matches!(
            publish(),
            Err(PreparedServingError::LiveGenerationOverlap)
        ));
        drop(big);
        let mut remaining = Duration::ZERO;
        f.registry
            .wait_for_space(observed, &mut remaining, &mut false, None)
            .unwrap();
        assert!(publish().is_ok());
        drop(small);
    }

    #[test]
    fn a_stale_repair_flight_rechecks_readiness_before_detaching_an_unrelated_term() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let key = product_target_keys(&terms[1]).remove(0);
        let (_sql, _original) = corrupt_section(&f, &key);
        fail_foreground_target(&f, &terms[1], &key);
        let selected = f.select(&terms[0], Duration::ZERO).unwrap();
        let old = selected.local().unwrap();
        let scope = RequestedScope {
            repairing: true,
            repair_targets: BTreeSet::from([key.clone()]),
            window: Arc::downgrade(&old.window),
            coverage: RequestedScope::coverage(&old.window, &terms[1]),
            term: &terms[1],
            targets: std::slice::from_ref(&key),
            read: PreparedRead::CatalogAndOpen,
        };
        let storage = f.routes.storage();
        publish_target_catalog(&mut storage.lock().unwrap(), &key, 9);
        let current = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        assert!(
            !current.source().targets[&key].ready && current.resident_term() == Some(&terms[0])
        );
        let started = f.metrics().term_builds_started;
        let result = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &f.routes.open_runtime(),
            cancellation: None,
            isolate: true,
        }
        .foreground_attempt(&storage, &scope, Duration::ZERO, &mut false, &mut false);
        assert!(matches!(result, Err(PreparedServingError::SupersededBuild)));
        assert!(Arc::ptr_eq(
            &current,
            &f.registry.snapshot_for_rebuild().unwrap()
        ));
        assert_eq!(f.metrics().term_builds_started, started);
    }

    #[test]
    fn queued_repair_checks_missing_state_in_sqlite_before_releasing_the_selected_term() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..2], 0);
        let key = product_target_keys(&terms[1]).remove(0);
        drop(f.select(&terms[0], Duration::ZERO).unwrap());
        let sql = Connection::open(f.directory.path().join("calendar.db")).unwrap();
        sql.execute(
            "UPDATE open_batch_state SET lkg_attempt_id='invalid' WHERE target_id=?1",
            [target_id(&key)],
        )
        .unwrap();
        let current = f.routes.rebuild_prepared_serving_snapshot().unwrap();
        let old = current.local().unwrap();
        assert!(
            old.window.unavailable_targets.contains(&key)
                && !old.window.source.targets.contains_key(&key)
        );
        let scope = RequestedScope {
            repairing: true,
            repair_targets: BTreeSet::from([key.clone()]),
            window: Arc::downgrade(&old.window),
            coverage: RequestedScope::coverage(&old.window, &terms[1]),
            term: &terms[1],
            targets: std::slice::from_ref(&key),
            read: PreparedRead::CatalogAndOpen,
        };
        let open = f.routes.open_runtime();
        let builder = LocalBuilder {
            registry: &f.registry,
            runtime: &f.runtime,
            open_runtime: &open,
            cancellation: None,
            isolate: true,
        };
        let verify = || {
            builder.foreground_attempt(
                &f.routes.storage(),
                &scope,
                Duration::ZERO,
                &mut false,
                &mut false,
            )
        };
        assert!(verify().is_err_and(|e| e.is_source_integrity_failure()));
        sql.execute(
            "UPDATE open_batch_state SET lkg_attempt_id=NULL WHERE target_id=?1",
            [target_id(&key)],
        )
        .unwrap();
        assert!(matches!(
            verify(),
            Err(PreparedServingError::SupersededBuild)
        ));
        assert_eq!(current.resident_term(), Some(&terms[0]));
        assert!(Arc::ptr_eq(
            &current,
            &f.registry.snapshot_for_rebuild().unwrap()
        ));
    }

    #[test]
    fn intrinsic_capacity_is_memoized_until_the_term_publication_changes() {
        let terms = nine_target_terms();
        let f = Fixture::new(&terms[..1], 0);
        let storage = f.routes.storage();
        for key in product_target_keys(&terms[1]) {
            let mut db = storage.lock().unwrap();
            publish_target_catalog(&mut db, &key, 48 << 20);
            publish_target_open_lkg(&mut db, &key);
        }
        f.routes.rebuild_prepared_serving_snapshot().unwrap();
        for attempt in 0..2 {
            if attempt == 1 {
                let epoch = f
                    .registry
                    .mark_full_dirty(Some(product_target_keys(&terms[1]).remove(0)))
                    .unwrap();
                f.registry.rollback_full_dirty(epoch);
            }
            assert!(matches!(
                f.select(&terms[1], Duration::ZERO),
                Err(PreparedServingError::ResidentBudgetExceeded { .. })
            ));
            assert_eq!(f.metrics().term_builds_started, 1);
        }
        let ok = f.select(&terms[0], Duration::ZERO).unwrap();
        assert_eq!(ok.resident_term(), Some(&terms[0]));
        assert!(matches!(
            f.select(&terms[1], Duration::ZERO),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        assert_eq!(f.metrics().term_builds_started, 2);
        assert_eq!(f.metrics().budget_rejections, 3);
        assert!(Arc::ptr_eq(
            ok.generation(),
            f.registry.snapshot().unwrap().generation()
        ));
        drop(ok);
        let key = product_target_keys(&terms[1]).remove(0);
        publish_target_catalog(&mut storage.lock().unwrap(), &key, 0);
        publish_target_open_lkg(&mut storage.lock().unwrap(), &key);
        f.routes.rebuild_prepared_serving_snapshot().unwrap();
        let recovered = f.select(&terms[1], Duration::ZERO).unwrap();
        assert_eq!(recovered.resident_term(), Some(&terms[1]));
        eprintln!("intrinsic capacity metrics {:?}", f.metrics());
    }

    #[test]
    fn nine_and_fifteen_large_targets_start_dormant_and_each_term_fits_after_drain() {
        let terms = fifteen_target_terms(fixture_now());
        let f = Fixture::new(&terms[2..], CAPACITY_NOTE_BYTES);
        assert!(f.directory.path().is_dir());
        let exercise = |f: &Fixture, terms: &[TermId]| {
            assert_eq!(f.metrics().term_builds_started, 0);
            assert!(
                f.registry
                    .snapshot()
                    .unwrap()
                    .local()
                    .unwrap()
                    .fts
                    .is_none()
            );
            for term in terms {
                let b = f.select(term, Duration::ZERO).unwrap();
                assert_eq!(b.resident_term(), Some(term));
                assert!(product_target_keys(term).iter().all(|k| b.is_resident(k)));
                assert!(f.metrics().resident_estimated_bytes >= 3 * 4 * CAPACITY_NOTE_BYTES as u64);
            }
            let m = f.metrics();
            assert_eq!(
                (
                    m.term_builds_started,
                    m.term_builds_published,
                    m.budget_rejections
                ),
                (terms.len() as u64, terms.len() as u64, 0)
            );
            assert!(m.peak_estimated_bytes < PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET);
            eprintln!("{} ready targets {:?}", terms.len() * 3, m);
        };
        exercise(&f, &terms[2..]);
        let storage = f.routes.storage();
        {
            let mut db = storage.lock().unwrap();
            for key in window_targets(&terms[..2]) {
                publish_target_catalog(&mut db, &key, CAPACITY_NOTE_BYTES);
                publish_target_open_lkg(&mut db, &key);
            }
            publish_selector_discovery(&mut db, &terms, &window_targets(&terms));
        }
        let Fixture {
            runtime,
            directory,
            routes,
            registry,
        } = f;
        drop(routes);
        drop(registry);
        let routes = SharedProductRoutes::new(storage, runtime.clone(), Arc::default());
        let registry = routes.prepared_serving_registry();
        exercise(
            &Fixture {
                routes,
                registry,
                runtime,
                directory,
            },
            &terms,
        );
    }
}

#[cfg(test)]
pub(super) mod fixture {
    use super::*;
    use bcsp_contracts::{SectionKey, SystemTraceIdSource, TraceIdSource};
    use bcsp_operational_storage::{
        BeginOpenPullAttemptCommand, EmptySnapshotDecision, FinishOpenPullFailureCommand,
        FinishOpenPullSuccessCommand, OpenHttpAuditMetadata, OpenRequestLane,
    };
    use bcsp_rutgers_client::{
        DiscoverySnapshot, DiscoverySourceInput, SourceProvenance, decode_catalog_payload,
        decode_discovery_payload,
    };
    use serde_json::json;

    pub(crate) const FIXTURE_NOW_RFC3339: &str = "2026-12-05T17:00:00Z";
    pub(crate) const CAPACITY_NOTE_BYTES: usize = 22 << 20;
    pub(crate) const SHARED_SUBJECT: &str = "198";
    pub(crate) const SELECTOR_SUBJECT_LABEL: &str = "Computer Science (Selector)";

    pub(crate) fn fixture_now() -> time::OffsetDateTime {
        time::OffsetDateTime::parse(
            FIXTURE_NOW_RFC3339,
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
    }
    pub(crate) fn nine_target_terms() -> Vec<TermId> {
        ["92026", "02027", "12027"]
            .map(|t| t.try_into().unwrap())
            .to_vec()
    }
    pub(crate) fn fifteen_target_terms(now: time::OffsetDateTime) -> Vec<TermId> {
        RutgersTermWindow::at(now, RutgersTermWindowScope::Local)
            .unwrap()
            .visible_terms()
            .iter()
            .map(|t| t.term().clone())
            .collect()
    }
    pub(crate) fn window_targets(terms: &[TermId]) -> Vec<TermCampusKey> {
        terms.iter().flat_map(product_target_keys).collect()
    }

    pub(crate) fn publish_selector_discovery(
        db: &mut OperationalStorage,
        terms: &[TermId],
        keys: &[TermCampusKey],
    ) {
        publish_selector_with_term_label(db, terms, keys, None);
    }

    pub(crate) fn publish_selector_with_term_label(
        db: &mut OperationalStorage,
        terms: &[TermId],
        keys: &[TermCampusKey],
        label: Option<&str>,
    ) {
        let terms: Vec<_> = terms
            .iter()
            .map(|term| {
                json!({"termId":term,"year":term.as_str()[1..].parse::<u16>().unwrap(),
            "termCode":&term.as_str()[..1],"display":label.unwrap_or(term.as_str()),"published":true})
            })
            .collect();
        let campuses: Vec<_> = crate::PRODUCT_CAMPUS_CODES
            .iter()
            .map(|code| json!({"campusCode":code,"display":code,"enabled":true}))
            .collect();
        let targets: Vec<_> = keys
            .iter()
            .map(|key| json!({"termId":key.term(),"campusCode":key.campus(),"enabled":true}))
            .collect();
        let subjects:Vec<_>=keys.iter().map(|key|json!({"termId":key.term(),"campusCode":key.campus(),"subjectCode":SHARED_SUBJECT,"display":SELECTOR_SUBJECT_LABEL,"enabled":true})).collect();
        let body=serde_json::to_vec(&json!({"sourceVersion":"test","terms":terms,"campuses":campuses,"targets":targets,"subjects":subjects})).unwrap();
        let input = DiscoverySourceInput::selector(
            decode_discovery_payload(&body).unwrap(),
            SourceProvenance::from_body("SELECTOR", FIXTURE_NOW_RFC3339, &body),
        );
        let selector = DiscoverySnapshot::try_from_bundle(vec![input]).unwrap();
        db.apply_discovery_refresh(
            bcsp_catalog::to_discovery_refresh_command(
                &selector,
                SystemTraceIdSource.next_trace_id(),
                FIXTURE_NOW_RFC3339,
                FIXTURE_NOW_RFC3339,
            )
            .unwrap(),
        )
        .unwrap();
    }

    pub(crate) fn publish_target_catalog(
        db: &mut OperationalStorage,
        key: &TermCampusKey,
        notes: usize,
    ) {
        publish_catalog_with_notes(db, key, "n".repeat(notes));
    }

    pub(crate) fn publish_catalog_with_notes(
        db: &mut OperationalStorage,
        key: &TermCampusKey,
        notes: String,
    ) {
        publish_catalog_with_text(db, key, "unitNotes", notes);
    }

    pub(crate) fn publish_catalog_with_text(
        db: &mut OperationalStorage,
        key: &TermCampusKey,
        field: &str,
        notes: String,
    ) {
        let mut courses = [
            json!({"campusCode":key.campus(),"courseString":"01:198:111","subject":"198","subjectDescription":"Computer Science",
                "courseNumber":"111","title":"Algorithms","coreCodes":[{"code":"CCO"}],
                "sections":[{"index":"10001","number":"01","campusCode":key.campus(),"meetingTimes":[]}]}),
            json!({"campusCode":key.campus(),"courseString":"01:198:222","subject":"198","subjectDescription":"Computer Science","courseNumber":"222",
                "title":"Topics","sections":[]}),
        ];
        if field == "specialPermissionAddCodeDescription" {
            courses[0]["sections"][0][field] = notes.into();
        } else {
            courses[1][field] = notes.into();
        }
        publish_catalog_body(db, key, serde_json::to_vec(&courses).unwrap());
    }

    pub(crate) fn publish_catalog_body(
        db: &mut OperationalStorage,
        key: &TermCampusKey,
        body: Vec<u8>,
    ) {
        let command = catalog_body_command(key, body);
        db.apply_catalog_refresh(
            command,
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
    }
    pub(super) fn catalog_body_command(
        key: &TermCampusKey,
        body: Vec<u8>,
    ) -> bcsp_operational_storage::CatalogRefreshCommand {
        let courses = decode_catalog_payload(&body).unwrap();
        let source = SourceProvenance::from_body("CATALOG", FIXTURE_NOW_RFC3339, &body);
        drop(body);
        let catalog = bcsp_catalog::normalize_target(key.clone(), courses, source).unwrap();
        bcsp_catalog::to_catalog_refresh_command(
            &catalog,
            SystemTraceIdSource.next_trace_id(),
            FIXTURE_NOW_RFC3339,
            FIXTURE_NOW_RFC3339,
        )
        .unwrap()
    }

    fn begin_open(db: &mut OperationalStorage, key: &TermCampusKey) -> bcsp_contracts::TraceId {
        let attempt_id = SystemTraceIdSource.next_trace_id();
        db.begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
            target: key.clone(),
            attempt_id,
            run_id: SystemTraceIdSource.next_trace_id(),
            captured_catalog_content_version: db
                .complete_target_snapshot_state(key)
                .unwrap()
                .catalog_content_version,
            started_at: FIXTURE_NOW_RFC3339.to_owned(),
            rutgers_day: "2026-12-05".to_owned(),
            lane: OpenRequestLane::General,
            requested_interval_seconds: Some(30),
            effective_interval_seconds: Some(30),
            schedule_lag_ms: None,
        })
        .unwrap();
        attempt_id
    }
    pub(crate) fn publish_target_open_lkg(db: &mut OperationalStorage, key: &TermCampusKey) {
        let attempt_id = begin_open(db, key);
        let section =
            SectionKey::try_new(key.term().as_str(), key.campus().as_str(), "10001").unwrap();
        db.finish_open_pull_success(FinishOpenPullSuccessCommand {
            gate_hold: false,
            gate_catalog_set_identity: None,
            attempt_id,
            completed_at: FIXTURE_NOW_RFC3339.to_owned(),
            open_sections: vec![section],
            source_value_count: 1,
            watched_sections: Vec::new(),
            http: OpenHttpAuditMetadata {
                http_status: Some(200),
                decoded_bytes: Some(9),
                decoded_body_sha256: Some(bcsp_rutgers_client::sha256_hex(br#"["10001"]"#)),
                content_type: Some("application/json".into()),
                ..Default::default()
            },
        })
        .unwrap();
    }
    pub(crate) fn record_target_open_failure(db: &mut OperationalStorage, key: &TermCampusKey) {
        let attempt_id = begin_open(db, key);
        db.finish_open_pull_failure(&FinishOpenPullFailureCommand {
            attempt_id,
            completed_at: FIXTURE_NOW_RFC3339.to_owned(),
            http: OpenHttpAuditMetadata {
                http_status: Some(503),
                ..Default::default()
            },
            error_code: "OPEN_TRANSIENT_HTTP".into(),
            diagnostic_token: None,
        })
        .unwrap();
    }
    pub(crate) fn seed_full_window(
        db: &mut OperationalStorage,
        terms: &[TermId],
        notes: usize,
    ) -> Vec<TermCampusKey> {
        let keys = window_targets(terms);
        publish_selector_discovery(db, terms, &keys);
        for key in &keys {
            publish_target_catalog(db, key, notes);
            publish_target_open_lkg(db, key);
        }
        keys
    }
}
