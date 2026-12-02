use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use bcsp_catalog::{ProjectionError, to_catalog_discovery_response_v1, to_normalized_catalog_v1};
use bcsp_contracts::{
    CatalogContentVersion, CatalogDiscoveryResponseV1, CatalogSubjectProvenanceV1, FilterFieldId,
    FilterOptionV2, FilterOptionsFieldV2, FilterSearchTextV1, InvalidDynamicFilterValueV3,
    LiveOpenEvidenceV1, LiveOpenStateV1, MatchReasonCode, NormalizedCatalogV1,
    NormalizedFilterValuesV1, ServiceRuntimeV1, TermCampusKey,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowError, RutgersTermWindowScope};
use bcsp_open::{OpenFreshnessError, OpenProjectionError};
use bcsp_operational_storage::{
    CourseFtsScan, CourseFtsSignatures, CourseTextSearchTokens, CourseVariantSearchHit,
    DiscoveryState, OperationalStorage, PublishedCatalogSnapshot, StorageError,
};
use bcsp_operational_storage::{
    OpenAttemptCounters, OpenAttemptRecord, OpenBatchObservation, OpenBatchState,
    OpenCatalogSnapshot, OpenSectionCurrent, PublishedCourseFtsDocument, StorageResult,
};
use bcsp_query::{
    CorpusError, OpenEvidence, PreparedCatalogCorpus,
    PreparedOpenOverlay as PreparedQueryOpenOverlay, QueryError, TextHit, TextHitPlan,
    TextHitPlanError, TextTargetVersion,
};
use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{
    ApplicationClock, OpenRuntimeSnapshotRegistry, OpenRuntimeSnapshotRegistryError, RefreshPolicy,
    RefreshPolicyProvider, SharedRuntimeContext, SharedRuntimeError, SystemApplicationClock,
    is_product_campus, product_target_keys,
};

#[derive(Clone)]
pub struct PreparedServingRebuildDemand {
    sender: mpsc::UnboundedSender<PreparedRebuildRequest>,
    registry: Arc<PreparedServingRegistry>,
    lifecycle: PublicationLifecycle,
}

#[derive(Clone)]
struct PublicationLifecycle {
    state: Arc<(Mutex<PublicationLifecycleState>, Condvar)>,
}

struct PublicationLifecycleState {
    accepting: bool,
    active_admissions: usize,
}

const PREPARED_SHUTDOWN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a request path waits for a committed publication barrier to clear
/// before it gives up with [`PreparedServingError::SnapshotRebuilding`].
///
/// The measured Committed window in the released local build is 3.5-4.5 s
/// (the worker's own Open projection plus a few queued route projections),
/// so five seconds covers today's worst case with margin while staying well
/// under a user's "hung" perception. Once the rebuild window shrinks this is
/// only the safety cap; the public runtime chooses a shorter wait because its
/// request waiters and the rebuild share one blocking pool.
pub const PREPARED_REQUEST_ADMISSION_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct PreparedRebuildCancellation {
    requested: Arc<AtomicBool>,
}

impl PreparedRebuildCancellation {
    fn request(&self) {
        self.requested.store(true, Ordering::Release);
    }

    fn check(&self) -> Result<(), PreparedServingError> {
        if self.requested.load(Ordering::Acquire) {
            Err(PreparedServingError::RebuildCancelled)
        } else {
            Ok(())
        }
    }

    fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
}

impl Default for PublicationLifecycle {
    fn default() -> Self {
        Self {
            state: Arc::new((
                Mutex::new(PublicationLifecycleState {
                    accepting: true,
                    active_admissions: 0,
                }),
                Condvar::new(),
            )),
        }
    }
}

impl PublicationLifecycle {
    fn begin(&self) -> Result<PublicationLifecycleAdmission, PreparedServingError> {
        let (state, _) = &*self.state;
        let mut state = state
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        if !state.accepting {
            return Err(PreparedServingError::PublicationWorkerUnavailable);
        }
        state.active_admissions = state.active_admissions.saturating_add(1);
        Ok(PublicationLifecycleAdmission {
            lifecycle: self.clone(),
            active: true,
        })
    }

    fn stop_and_wait(&self, timeout: std::time::Duration) -> bool {
        let (state, changed) = &*self.state;
        let Ok(mut state) = state.lock() else {
            return false;
        };
        state.accepting = false;
        let deadline = Instant::now() + timeout;
        while state.active_admissions > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let Ok((next, timed)) = changed.wait_timeout(state, remaining) else {
                return false;
            };
            state = next;
            if timed.timed_out() && state.active_admissions > 0 {
                return false;
            }
        }
        true
    }

    fn stop_accepting(&self) {
        let (state, changed) = &*self.state;
        if let Ok(mut state) = state.lock() {
            state.accepting = false;
            changed.notify_all();
        }
    }
}

struct PublicationLifecycleAdmission {
    lifecycle: PublicationLifecycle,
    active: bool,
}

impl Drop for PublicationLifecycleAdmission {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let (state, changed) = &*self.lifecycle.state;
        if let Ok(mut state) = state.lock() {
            state.active_admissions = state.active_admissions.saturating_sub(1);
            changed.notify_all();
        }
        self.active = false;
    }
}

/// A short publication barrier installed immediately before the authoritative
/// SQLite transaction. Dropping an uncommitted barrier restores admission;
/// committing it queues the rebuild while retaining the dirty gate.
pub struct PreparedServingPublicationBarrier {
    demand: PreparedServingRebuildDemand,
    epoch: u64,
    committed: bool,
    _lifecycle: PublicationLifecycleAdmission,
}

pub struct PreparedOpenPublicationBarrier {
    demand: PreparedServingRebuildDemand,
    target: TermCampusKey,
    admission: Option<OpenDirtyAdmission>,
    _lifecycle: PublicationLifecycleAdmission,
}

impl PreparedOpenPublicationBarrier {
    pub fn commit(self) {
        self.finish(true);
    }

    /// The terminal attempt preserved the LKG and cannot make a new target ready.
    pub fn commit_without_readiness_change(self) {
        self.finish(false);
    }

    fn finish(mut self, may_enable_readiness: bool) {
        let Some(admission) = self.admission.take() else {
            return;
        };
        if let Err(error) = self.demand.registry.commit_open_dirty(
            &self.target,
            admission.epoch,
            may_enable_readiness,
            &self.demand.sender,
        ) {
            tracing::error!(target: "bcsp_prepared_serving", ?error, open_target = ?self.target,
                epoch = admission.epoch, "committed Open ticket remains closed until its rebuild");
        }
    }
}

impl Drop for PreparedOpenPublicationBarrier {
    fn drop(&mut self) {
        if let Some(admission) = self.admission.take() {
            self.demand
                .registry
                .rollback_open_dirty(&self.target, admission);
        }
    }
}

impl PreparedServingPublicationBarrier {
    pub fn commit(mut self) {
        self.committed = true;
        if let Err(error) = self
            .demand
            .registry
            .commit_full_dirty(self.epoch, &self.demand.sender)
        {
            tracing::error!(target: "bcsp_prepared_serving", ?error, epoch = self.epoch,
                "committed Catalog ticket remains closed until its rebuild");
        }
    }

    pub fn commit_as_open(mut self, target: TermCampusKey) {
        self.committed = true;
        if let Err(error) = self.demand.registry.convert_full_dirty_to_open(
            self.epoch,
            &target,
            &self.demand.sender,
        ) {
            tracing::error!(target: "bcsp_prepared_serving", ?error, epoch = self.epoch,
                "committed candidate terminal remains gated until its rebuild");
        }
    }
}

impl Drop for PreparedServingPublicationBarrier {
    fn drop(&mut self) {
        if !self.committed {
            self.demand.registry.rollback_full_dirty(self.epoch);
        }
    }
}

impl PreparedServingRebuildDemand {
    pub fn begin_publication(
        &self,
    ) -> Result<PreparedServingPublicationBarrier, PreparedServingError> {
        self.begin_catalog_publication(None)
    }

    /// Gates the affected target and merged discovery while its Catalog is published.
    pub fn begin_target_publication(
        &self,
        target: TermCampusKey,
    ) -> Result<PreparedServingPublicationBarrier, PreparedServingError> {
        self.begin_catalog_publication(Some(target))
    }

    fn begin_catalog_publication(
        &self,
        target: Option<TermCampusKey>,
    ) -> Result<PreparedServingPublicationBarrier, PreparedServingError> {
        let lifecycle = self.lifecycle.begin()?;
        Ok(PreparedServingPublicationBarrier {
            demand: self.clone(),
            epoch: self.registry.mark_full_dirty(target)?,
            committed: false,
            _lifecycle: lifecycle,
        })
    }

    pub fn begin_open_publication(
        &self,
        target: TermCampusKey,
    ) -> Result<PreparedOpenPublicationBarrier, PreparedServingError> {
        let lifecycle = self.lifecycle.begin()?;
        let admission = self.registry.mark_open_dirty(&target)?;
        Ok(PreparedOpenPublicationBarrier {
            demand: self.clone(),
            target,
            admission: Some(admission),
            _lifecycle: lifecycle,
        })
    }
}

#[derive(Debug)]
enum PreparedRebuildRequest {
    Full(u64),
    Open(TermCampusKey, u64),
    Shutdown,
}

/// One dirty/coalescing worker per process. Full Catalog rebuilds dominate
/// pending Open overlays; events arriving during build remain queued and force
/// another pass before the worker becomes idle.
pub struct PreparedServingRebuildRuntime {
    generation: u64,
    demand: PreparedServingRebuildDemand,
    cancellation: PreparedRebuildCancellation,
    task: Option<JoinHandle<()>>,
}

/// Marks the worker gone when its task ends for any reason (ordered shutdown,
/// abort, or panic): new publications are refused, and request waiters parked
/// on a committed ticket are released so they fail fast instead of sitting out
/// their full admission wait behind a worker that will never clear it.
struct PublicationWorkerGuard {
    generation: u64,
    lifecycle: PublicationLifecycle,
    registry: Arc<PreparedServingRegistry>,
}

impl Drop for PublicationWorkerGuard {
    fn drop(&mut self) {
        self.lifecycle.stop_accepting();
        self.registry.close_worker(self.generation);
    }
}

impl PreparedServingRebuildRuntime {
    pub fn spawn<S, P>(
        storage: S,
        policy: P,
        counter_audience: bcsp_open::OpenCounterAudience,
        open_runtime: Arc<OpenRuntimeSnapshotRegistry>,
        registry: Arc<PreparedServingRegistry>,
    ) -> Self
    where
        S: crate::ProductStorageAccess + Clone + Send + 'static,
        P: RefreshPolicyProvider + Clone + Send + 'static,
    {
        Self::spawn_with_clock(
            storage,
            policy,
            counter_audience,
            open_runtime,
            registry,
            SystemApplicationClock,
        )
    }

    pub fn spawn_with_clock<S, P, C>(
        storage: S,
        policy: P,
        counter_audience: bcsp_open::OpenCounterAudience,
        open_runtime: Arc<OpenRuntimeSnapshotRegistry>,
        registry: Arc<PreparedServingRegistry>,
        clock: C,
    ) -> Self
    where
        S: crate::ProductStorageAccess + Clone + Send + 'static,
        P: RefreshPolicyProvider + Clone + Send + 'static,
        C: ApplicationClock + Clone + 'static,
    {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let lifecycle = PublicationLifecycle::default();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: lifecycle.clone(),
        };
        let cancellation = PreparedRebuildCancellation::default();
        let worker_cancellation = cancellation.clone();
        // A registry outlives its worker in tests and across restarts; a new
        // worker re-arms request waiting that an earlier worker's exit closed.
        let generation = registry.reopen(&demand.sender);
        let guard_registry = Arc::clone(&registry);
        let task = tokio::spawn(async move {
            let _worker_guard = PublicationWorkerGuard {
                generation,
                lifecycle,
                registry: guard_registry,
            };
            let service_runtime = match counter_audience {
                bcsp_open::OpenCounterAudience::Local { .. } => ServiceRuntimeV1::Local,
                bcsp_open::OpenCounterAudience::Public => ServiceRuntimeV1::Public,
            };
            let mut full_epochs = BTreeSet::new();
            let mut open_targets: BTreeMap<TermCampusKey, BTreeSet<u64>> = BTreeMap::new();
            let mut retry_full = BTreeSet::new();
            let mut retry_open = BTreeMap::new();
            let mut separate_open = BTreeMap::<TermCampusKey, BTreeSet<u64>>::new();
            let mut retry_at = None;
            'worker: loop {
                while let Ok(request) = receiver.try_recv() {
                    if merge_rebuild_request(request, &mut full_epochs, &mut open_targets) {
                        break 'worker;
                    }
                }
                if worker_cancellation.requested() {
                    break;
                }
                if retry_at.is_some_and(|at| tokio::time::Instant::now() >= at) {
                    // A successor worker can already have completed tickets
                    // queued by a retiring worker.
                    let Ok(dirty) = registry.dirty.lock() else {
                        break;
                    };
                    retry_full.retain(|id| dirty.full_epochs.contains_key(id));
                    retry_open.retain(|key, ids: &mut BTreeSet<u64>| {
                        let Some(active) = dirty.open_epochs.get(key) else {
                            return false;
                        };
                        ids.retain(|id| active.get(id).is_some_and(OpenPhase::committed));
                        !ids.is_empty()
                    });
                    drop(dirty);
                    full_epochs.append(&mut retry_full);
                    requeue_open_tickets(&mut separate_open, std::mem::take(&mut retry_open));
                    retry_at = None;
                }
                if full_epochs.is_empty() && open_targets.is_empty() && separate_open.is_empty() {
                    let request = match retry_at {
                        Some(at) => tokio::select! {
                            request = receiver.recv() => request,
                            _ = tokio::time::sleep_until(at) => continue,
                        },
                        None => receiver.recv().await,
                    };
                    let Some(request) = request else { break };
                    if merge_rebuild_request(request, &mut full_epochs, &mut open_targets) {
                        break;
                    }
                    continue;
                }
                let executed_full_epochs = std::mem::take(&mut full_epochs);
                let execute_full = !executed_full_epochs.is_empty();
                let mut executed_open_epochs = if execute_full {
                    BTreeMap::new()
                } else if let Some((target, mut epochs)) = separate_open.pop_first() {
                    if let Some(new) = open_targets.remove(&target) {
                        epochs.extend(new);
                    }
                    BTreeMap::from([(target, epochs)])
                } else {
                    std::mem::take(&mut open_targets)
                };
                if !execute_full {
                    registry.retire_inactive_open(&mut executed_open_epochs, generation);
                    if executed_open_epochs.is_empty() {
                        continue;
                    }
                }
                let build_epochs = executed_full_epochs.clone();
                let targets = executed_open_epochs.keys().cloned().collect::<Vec<_>>();
                let build_storage = storage.clone();
                let policy = policy.clone();
                let open_runtime = Arc::clone(&open_runtime);
                let build_registry = Arc::clone(&registry);
                let build_cancellation = worker_cancellation.clone();
                let build_clock = clock.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let runtime = SharedRuntimeContext::new(counter_audience, build_clock, policy);
                    if execute_full {
                        rebuild_prepared_serving_from_access_with_cancellation(
                            &build_storage,
                            &runtime,
                            &open_runtime,
                            service_runtime,
                            &build_registry,
                            &build_cancellation,
                            WorkerBuild {
                                generation,
                                full_epochs: Some(&build_epochs),
                            },
                        )
                    } else {
                        rebuild_prepared_open_from_access_with_cancellation(
                            &build_storage,
                            &runtime,
                            &open_runtime,
                            &targets,
                            &build_registry,
                            &build_cancellation,
                            generation,
                        )
                    }
                })
                .await;
                let result = result.unwrap_or_else(|error| {
                    tracing::error!(target: "bcsp_prepared_serving", ?error, "prepared build task failed");
                    Err(PreparedServingError::PublicationWorkerUnavailable)
                });

                if worker_cancellation.requested() {
                    break;
                }
                match result {
                    Ok(_) if execute_full => {
                        if let Ok(dirty) = registry.dirty.lock() {
                            retry_full.extend(
                                executed_full_epochs
                                    .iter()
                                    .filter(|epoch| dirty.full_epochs.contains_key(epoch)),
                            );
                        }
                    }
                    Ok(_) => {
                        for (target, epochs) in &executed_open_epochs {
                            registry.clear_open_tickets(target, epochs, Some(generation));
                        }
                    }
                    Err(PreparedServingError::RebuildCancelled) => break,
                    Err(
                        ref error @ (PreparedServingError::TargetNotPrepared(_)
                        | PreparedServingError::SnapshotUnavailable
                        | PreparedServingError::PreparedDictionaryUnavailable),
                    ) if !execute_full => {
                        // Promote the missing target and requeue the other Open tickets.
                        let promoted = if let PreparedServingError::TargetNotPrepared(target) =
                            error
                            && let Some(ids) = executed_open_epochs.remove(target)
                        {
                            BTreeMap::from([(target.clone(), ids)])
                        } else {
                            std::mem::take(&mut executed_open_epochs)
                        };
                        match registry.promote_open_tickets_to_full(&promoted) {
                            Ok(_) => {}
                            Err(error) => {
                                tracing::error!(target: "bcsp_prepared_serving", ?error, "Open ticket promotion failed");
                                requeue_open_tickets(&mut retry_open, promoted);
                            }
                        }
                        requeue_open_tickets(&mut open_targets, executed_open_epochs);
                    }
                    Err(
                        PreparedServingError::PublicationChanged
                        | PreparedServingError::SupersededBuild,
                    ) => {
                        // A successful subsequent pass must acknowledge these exact tickets.
                        retry_full.extend(executed_full_epochs);
                        requeue_open_tickets(&mut retry_open, executed_open_epochs);
                        retry_at.get_or_insert_with(|| {
                            tokio::time::Instant::now() + Duration::from_millis(10)
                        });
                    }
                    Err(error) => {
                        tracing::warn!(target: "bcsp_prepared_serving", ?error, "prepared serving rebuild failed");
                        if execute_full {
                            let check_storage = storage.clone();
                            let check_registry = registry.clone();
                            let check_epochs = executed_full_epochs.clone();
                            let now = clock.now();
                            let verify_cancellation = worker_cancellation.clone();
                            let cleared = tokio::task::spawn_blocking(move || {
                                clear_unchanged_full_tickets(
                                    &check_storage,
                                    &check_registry,
                                    &check_epochs,
                                    now,
                                    generation,
                                    &verify_cancellation,
                                )
                            })
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_default();
                            retry_full.extend(executed_full_epochs.difference(&cleared).copied());
                        } else if executed_open_epochs.len() > 1 {
                            // Retry independently to identify a bad target and
                            // publish valid overlays for the rest of the batch.
                            requeue_open_tickets(&mut separate_open, executed_open_epochs);
                        } else {
                            requeue_open_tickets(&mut retry_open, executed_open_epochs);
                        }
                    }
                }
                if !retry_full.is_empty() || !retry_open.is_empty() {
                    retry_at.get_or_insert_with(|| {
                        tokio::time::Instant::now() + Duration::from_secs(1)
                    });
                }
            }
        });
        Self {
            generation,
            demand,
            cancellation,
            task: Some(task),
        }
    }

    pub fn demand(&self) -> PreparedServingRebuildDemand {
        self.demand.clone()
    }

    pub async fn shutdown(mut self) {
        self.cancellation.request();
        // Release request waiters before draining: the HTTP surface is torn
        // down after this worker, and a request parked on a ticket the
        // worker will no longer clear must not delay exit by its full wait.
        self.demand.registry.close_worker(self.generation);
        let _ = self.demand.sender.send(PreparedRebuildRequest::Shutdown);
        let drained = self
            .demand
            .lifecycle
            .stop_and_wait(PREPARED_SHUTDOWN_DRAIN_TIMEOUT);
        if !drained {
            tracing::warn!(
                target: "bcsp_prepared_serving",
                "prepared publication admissions did not drain before bounded shutdown",
            );
        }
        if let Some(task) = self.task.take() {
            let mut task = task;
            if tokio::time::timeout(PREPARED_SHUTDOWN_DRAIN_TIMEOUT, &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl Drop for PreparedServingRebuildRuntime {
    fn drop(&mut self) {
        self.cancellation.request();
        self.demand.lifecycle.stop_accepting();
        self.demand.registry.close_worker(self.generation);
        let _ = self.demand.sender.send(PreparedRebuildRequest::Shutdown);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn merge_rebuild_request(
    request: PreparedRebuildRequest,
    full_epochs: &mut BTreeSet<u64>,
    open_targets: &mut BTreeMap<TermCampusKey, BTreeSet<u64>>,
) -> bool {
    match request {
        PreparedRebuildRequest::Full(epoch) => {
            full_epochs.insert(epoch);
            false
        }
        PreparedRebuildRequest::Open(target, epoch) => {
            open_targets.entry(target).or_default().insert(epoch);
            false
        }
        PreparedRebuildRequest::Shutdown => true,
    }
}

fn requeue_open_tickets(
    pending: &mut BTreeMap<TermCampusKey, BTreeSet<u64>>,
    executed: BTreeMap<TermCampusKey, BTreeSet<u64>>,
) {
    for (target, epochs) in executed {
        pending.entry(target).or_default().extend(epochs);
    }
}

/// One ordered Catalog binding carried by every prepared request trace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedCatalogVectorEntry {
    pub target: TermCampusKey,
    pub content_version: CatalogContentVersion,
}

/// One ordered Catalog/Open binding carried by Search and Detail traces.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedOpenVectorEntry {
    pub target: TermCampusKey,
    pub catalog_content_version: CatalogContentVersion,
    pub observation_sequence: u64,
    /// Internal overlay generation. This distinguishes a later failed/unsafe
    /// attempt that intentionally preserves the public observation sequence.
    /// It is trace-only and never widens the ordinary response wire.
    pub attempt_sequence: u64,
}

#[derive(Clone, Debug)]
pub struct PreparedOpenOverlay {
    pub catalog_content_version: CatalogContentVersion,
    pub observation_sequence: u64,
    pub attempt_sequence: u64,
    last_failure_attempt_sequence: Option<u64>,
    execution_bytes: u64,
    execution: Option<Arc<PreparedQueryOpenOverlay>>,
}

impl PreparedOpenOverlay {
    fn matches_batch(&self, batch: Option<&bcsp_operational_storage::OpenBatchState>) -> bool {
        self.attempt_sequence == batch.map_or(0, |s| s.last_attempt_sequence)
            && self.observation_sequence == batch.map_or(0, |s| s.last_observation_sequence)
            && self.last_failure_attempt_sequence
                == batch.and_then(|s| s.last_failure_attempt_sequence)
    }
}

/// Immutable, version-bound serving generation.
///
/// Catalog projection, Open projection, option-dictionary source data and the
/// FTS5 index are built before this value is published. A request clones one
/// `Arc` and cannot observe a mixed generation if refresh publishes later.
pub struct PreparedServingSnapshot {
    foundation: Arc<PreparedCatalogFoundation>,
    open: BTreeMap<TermCampusKey, PreparedOpenOverlay>,
    resident_estimated_bytes: u64,
}

/// One admitted request generation plus the small precommit Open mask that was
/// observed at the same registry linearization point.
#[derive(Clone)]
pub struct PreparedServingBinding {
    snapshot: Arc<PreparedServingSnapshot>,
    forced_open_unavailable: BTreeSet<TermCampusKey>,
}

impl PreparedServingBinding {
    pub fn generation(&self) -> &Arc<PreparedServingSnapshot> {
        &self.snapshot
    }

    pub const fn forced_open_unavailable(&self) -> &BTreeSet<TermCampusKey> {
        &self.forced_open_unavailable
    }
}

impl Deref for PreparedServingBinding {
    type Target = PreparedServingSnapshot;

    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

struct PreparedCatalogFoundation {
    discovery: CatalogDiscoveryResponseV1,
    discovered_targets: BTreeSet<TermCampusKey>,
    catalogs: BTreeMap<TermCampusKey, PreparedTargetCatalog>,
    query_corpora: BTreeMap<String, Arc<PreparedCatalogCorpus>>,
    source_generation: FoundationSourceGeneration,
    fts: Arc<PreparedFtsIndex>,
    fts_signature: CourseFtsSignatures,
    fts_failed_targets: BTreeSet<TermCampusKey>,
    unavailable_targets: BTreeSet<TermCampusKey>,
    resident_estimated_bytes: u64,
}

#[derive(Clone)]
struct PreparedTargetCatalog {
    catalog: Arc<NormalizedCatalogV1>,
    dictionary: Arc<PreparedTargetDictionary>,
    catalog_json_bytes: u64,
    dictionary_estimated_bytes: u64,
}

impl PreparedTargetCatalog {
    fn with_publication(
        &self,
        generation: &FoundationTargetGeneration,
    ) -> Result<(Arc<NormalizedCatalogV1>, u64), PreparedServingError> {
        let missing = || StorageError::MissingPublishedObservation {
            scope: "prepared Catalog publication",
        };
        let observation = generation.publication.as_ref().ok_or_else(missing)?;
        let publication = bcsp_catalog::to_catalog_refresh_observation_v1(observation)?;
        if publication.content_version != Some(self.catalog.content_version)
            || publication.target != self.catalog.target
            || publication.counts.course_groups != self.catalog.course_groups.len() as u64
            || publication.counts.course_variants != self.catalog.course_variants.len() as u64
            || publication.counts.sections != self.catalog.sections.len() as u64
            || publication.counts.occurrences != self.catalog.occurrences.len() as u64
        {
            return Err(StorageError::InconsistentPublishedVersion {
                entity_kind: "prepared Catalog publication",
            }
            .into());
        }
        let payload_digest = publication.payload_digest.ok_or_else(missing)?;
        let previous = &self.catalog.provenance;
        if previous.observation_id == publication.observation_id
            && previous.observed_at == publication.finished_at
            && previous.payload_digest == payload_digest
        {
            return Ok((self.catalog.clone(), self.catalog_json_bytes));
        }
        let mut catalog = self.catalog.as_ref().clone();
        let old_bytes = serialized_bytes(&catalog.provenance)?;
        catalog.provenance.observation_id = publication.observation_id;
        catalog.provenance.observed_at = publication.finished_at;
        catalog.provenance.payload_digest = payload_digest;
        let bytes = self.catalog_json_bytes - old_bytes + serialized_bytes(&catalog.provenance)?;
        Ok((Arc::new(catalog), bytes))
    }

    fn build(
        catalog: Arc<NormalizedCatalogV1>,
        catalog_json_bytes: u64,
        terms: BTreeSet<String>,
        cancellation: Option<&PreparedRebuildCancellation>,
    ) -> Result<Self, PreparedServingError> {
        let dictionary = Arc::new(build_prepared_dictionary(&catalog, terms, cancellation)?);
        Ok(Self {
            catalog,
            catalog_json_bytes,
            dictionary_estimated_bytes: prepared_dictionary_estimated_bytes(&dictionary)?,
            dictionary,
        })
    }
}

struct PreparedTargetDictionary {
    options: BTreeMap<FilterOptionsFieldV2, Arc<[FilterOptionV2]>>,
    dynamic_values: BTreeMap<FilterFieldId, BTreeSet<String>>,
    keyword_fts_values: BTreeSet<String>,
    keyword_identifier_values: BTreeSet<String>,
}

const PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET: u64 = 512 * 1024 * 1024;
const PREPARED_SQLITE_CACHE_BYTE_BUDGET: u64 = 16 * 1024 * 1024;
const PREPARED_AGGREGATE_RESIDENT_BYTE_BUDGET: u64 =
    PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET + PREPARED_SQLITE_CACHE_BYTE_BUDGET;
static PREPARED_RESIDENT_HIGH_WATERMARK: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
struct FoundationSourceGeneration {
    scope: RutgersTermWindowScope,
    discovery: DiscoveryState,
    targets: BTreeMap<TermCampusKey, FoundationCatalogGeneration>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FoundationCatalogGeneration {
    catalog_content_version: u64,
    derivation_version: Option<u32>,
    accepted_semantic_sha256: Option<String>,
    section_count: u64,
    last_published: Option<bcsp_contracts::TraceId>,
    ready: bool,
}

impl FoundationCatalogGeneration {
    fn same_content(&self, other: &Self) -> bool {
        self.ready == other.ready
            && self.catalog_content_version == other.catalog_content_version
            && self.derivation_version == other.derivation_version
            && self.accepted_semantic_sha256 == other.accepted_semantic_sha256
            && self.section_count == other.section_count
    }
}

#[derive(Debug, Eq, PartialEq)]
struct FoundationTargetGeneration {
    catalog: FoundationCatalogGeneration,
    publication: Option<bcsp_operational_storage::RefreshObservation>,
    open_catalog_content_version: u64,
    open_lkg_attempt: Option<bcsp_contracts::TraceId>,
}

fn live_resident_peak<'a>(snapshots: impl Iterator<Item = &'a PreparedServingSnapshot>) -> u64 {
    let mut foundations = BTreeSet::new();
    let mut catalogs = BTreeSet::new();
    let mut dictionaries = BTreeSet::new();
    let mut corpora = BTreeSet::new();
    let mut indexes = BTreeSet::new();
    let mut overlays = BTreeSet::new();
    let mut peak = 0_u64;
    for snapshot in snapshots {
        let mut resident = snapshot.resident_estimated_bytes;
        let foundation = &snapshot.foundation;
        if foundations.insert(Arc::as_ptr(foundation)) {
            for entry in foundation.catalogs.values() {
                if !catalogs.insert(Arc::as_ptr(&entry.catalog)) {
                    resident = resident.saturating_sub(
                        entry
                            .catalog_json_bytes
                            .saturating_mul(4)
                            .saturating_add(arc_header_bytes()),
                    );
                }
                if !dictionaries.insert(Arc::as_ptr(&entry.dictionary)) {
                    resident = resident.saturating_sub(
                        entry
                            .dictionary_estimated_bytes
                            .saturating_add(arc_header_bytes()),
                    );
                }
            }
            for corpus in foundation.query_corpora.values() {
                if !corpora.insert(Arc::as_ptr(corpus)) {
                    resident = resident.saturating_sub(
                        corpus
                            .index_estimated_bytes()
                            .saturating_add(arc_header_bytes()),
                    );
                }
            }
            if foundation.fts.healthy() && !indexes.insert(Arc::as_ptr(&foundation.fts)) {
                resident = resident.saturating_sub(foundation.fts.prefix_bytes());
            }
        } else {
            resident = resident.saturating_sub(foundation.resident_estimated_bytes);
        }
        for overlay in snapshot.open.values() {
            if let Some(index) = &overlay.execution
                && !overlays.insert(Arc::as_ptr(index))
            {
                resident = resident
                    .saturating_sub(overlay.execution_bytes.saturating_add(arc_header_bytes()));
            }
        }
        peak = peak.saturating_add(resident);
    }
    peak.saturating_add(
        (indexes.len().saturating_sub(1) as u64).saturating_mul(PREPARED_SQLITE_CACHE_BYTE_BUDGET),
    )
}

impl PreparedServingSnapshot {
    fn replacement_peak(&self, previous: Option<&PreparedServingSnapshot>) -> u64 {
        live_resident_peak(std::iter::once(self).chain(previous))
    }

    pub fn discovery(&self) -> &CatalogDiscoveryResponseV1 {
        &self.foundation.discovery
    }

    pub fn discovery_at(&self, observed_at: time::OffsetDateTime) -> CatalogDiscoveryResponseV1 {
        let mut discovery = self.foundation.discovery.clone();
        discovery.observed_at = observed_at;
        discovery
    }

    pub fn is_discovered(&self, target: &TermCampusKey) -> bool {
        self.foundation.discovered_targets.contains(target)
    }

    pub fn is_ready(&self, target: &TermCampusKey) -> bool {
        self.foundation.catalogs.contains_key(target)
    }

    pub fn catalogs<'snapshot>(
        &'snapshot self,
        targets: &[TermCampusKey],
    ) -> Result<Vec<&'snapshot NormalizedCatalogV1>, PreparedServingError> {
        targets
            .iter()
            .map(|target| {
                self.foundation
                    .catalogs
                    .get(target)
                    .map(|entry| entry.catalog.as_ref())
                    .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))
            })
            .collect()
    }

    pub(crate) fn query_corpus(
        &self,
        target: &TermCampusKey,
    ) -> Result<&PreparedCatalogCorpus, PreparedServingError> {
        self.foundation
            .query_corpora
            .get(target.term().as_str())
            .map(Arc::as_ref)
            .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))
    }

    pub(crate) fn query_open_overlays<'snapshot>(
        &'snapshot self,
        targets: &[TermCampusKey],
    ) -> Result<Vec<&'snapshot PreparedQueryOpenOverlay>, PreparedServingError> {
        targets
            .iter()
            .map(|target| {
                self.open
                    .get(target)
                    .and_then(|overlay| overlay.execution.as_deref())
                    .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))
            })
            .collect()
    }

    pub fn open_evidence(
        &self,
        targets: &[TermCampusKey],
        now: time::OffsetDateTime,
    ) -> Result<Vec<OpenEvidence>, PreparedServingError> {
        let mut evidence = Vec::new();
        for target in targets {
            let overlay = self
                .open
                .get(target)
                .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))?;
            evidence.extend(
                overlay
                    .execution
                    .as_deref()
                    .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))?
                    .evidence()
                    .cloned()
                    .map(|evidence| materialize_open_evidence_at(evidence, now)),
            );
        }
        Ok(evidence)
    }

    pub fn catalog_vector(
        &self,
        targets: &[TermCampusKey],
    ) -> Result<Vec<PreparedCatalogVectorEntry>, PreparedServingError> {
        self.catalogs(targets).map(|catalogs| {
            catalogs
                .into_iter()
                .map(|catalog| PreparedCatalogVectorEntry {
                    target: catalog.target.clone(),
                    content_version: catalog.content_version,
                })
                .collect()
        })
    }

    pub fn open_vector(
        &self,
        targets: &[TermCampusKey],
    ) -> Result<Vec<PreparedOpenVectorEntry>, PreparedServingError> {
        targets
            .iter()
            .map(|target| {
                let overlay = self
                    .open
                    .get(target)
                    .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))?;
                Ok(PreparedOpenVectorEntry {
                    target: target.clone(),
                    catalog_content_version: overlay.catalog_content_version,
                    observation_sequence: overlay.observation_sequence,
                    attempt_sequence: overlay.attempt_sequence,
                })
            })
            .collect()
    }

    pub fn text_hit_plan(
        &self,
        targets: &[TermCampusKey],
        query: &FilterSearchTextV1,
    ) -> Result<TextHitPlan, PreparedServingError> {
        if !self.foundation.fts.healthy() || !self.foundation.unavailable_targets.is_empty() {
            return Err(PreparedServingError::PreparedFtsUnavailable);
        }
        let tokens = CourseTextSearchTokens::try_new(query.tokens())?;
        let catalogs = self.catalogs(targets)?;
        let mut bindings = Vec::with_capacity(catalogs.len());
        let mut hits = Vec::new();
        for catalog in catalogs {
            bindings.push(TextTargetVersion {
                target: catalog.target.clone(),
                content_version: catalog.content_version,
            });
            hits.extend(
                self.foundation
                    .fts
                    .search(&catalog.target, catalog.content_version.get(), &tokens)?
                    .into_iter()
                    .map(|hit| TextHit {
                        variant_key: hit.key,
                        fts_rank: hit.fts_rank,
                    }),
            );
        }
        TextHitPlan::try_new(query, bindings, hits).map_err(PreparedServingError::TextPlan)
    }

    pub fn keyword_terms(
        &self,
        target: &TermCampusKey,
        content_version: u64,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>, PreparedServingError> {
        self.require_catalog_version(target, content_version)?;
        self.foundation
            .fts
            .terms(target, content_version, query, limit)
    }

    pub fn keyword_exists(
        &self,
        target: &TermCampusKey,
        content_version: u64,
        term: &str,
    ) -> Result<bool, PreparedServingError> {
        self.require_catalog_version(target, content_version)?;
        self.foundation
            .fts
            .term_exists(target, content_version, term)
    }

    pub fn prepared_filter_options(
        &self,
        targets: &[TermCampusKey],
        field: FilterOptionsFieldV2,
        query: Option<&str>,
    ) -> Result<Vec<FilterOptionV2>, PreparedServingError> {
        if field == FilterOptionsFieldV2::Keyword && !self.foundation.fts.healthy() {
            return Err(PreparedServingError::PreparedFtsUnavailable);
        }
        let query = if matches!(
            field,
            FilterOptionsFieldV2::Keyword | FilterOptionsFieldV2::Instructor
        ) {
            query
        } else {
            None
        };
        let query_unicode = query.map(str::to_lowercase);
        let query_ascii = query.map(str::to_ascii_lowercase);
        let mut merged = BTreeMap::new();
        for target in targets {
            let dictionary = self
                .foundation
                .catalogs
                .get(target)
                .map(|entry| entry.dictionary.as_ref())
                .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))?;
            let options = dictionary
                .options
                .get(&field)
                .ok_or(PreparedServingError::PreparedDictionaryUnavailable)?;
            for option in options.iter().filter(|option| match field {
                FilterOptionsFieldV2::Keyword => query.is_none_or(|_| {
                    let fts_match = dictionary.keyword_fts_values.contains(&option.value)
                        && query_ascii
                            .as_ref()
                            .is_some_and(|query| option.value.to_ascii_lowercase().contains(query));
                    let identifier_match =
                        dictionary.keyword_identifier_values.contains(&option.value)
                            && query_unicode
                                .as_ref()
                                .is_some_and(|query| option.value.to_lowercase().contains(query));
                    fts_match || identifier_match
                }),
                FilterOptionsFieldV2::Instructor => query_unicode.as_ref().is_none_or(|query| {
                    option.value.to_lowercase().contains(query)
                        || option.label.to_lowercase().contains(query)
                }),
                _ => true,
            }) {
                insert_prepared_option(&mut merged, option.value.clone(), option.label.clone());
            }
        }
        let mut options = merged.into_values().collect::<Vec<_>>();
        sort_prepared_options(field, &mut options);
        Ok(options)
    }

    pub fn invalid_dynamic_filter_values(
        &self,
        targets: &[TermCampusKey],
        filters: &NormalizedFilterValuesV1,
    ) -> Result<Vec<InvalidDynamicFilterValueV3>, PreparedServingError> {
        for target in targets {
            if !self.foundation.catalogs.contains_key(target) {
                return Err(PreparedServingError::TargetNotPrepared(target.clone()));
            }
        }
        let mut invalid = Vec::new();
        if let Some(keywords) = filters.keywords() {
            if !self.foundation.fts.healthy() {
                return Err(PreparedServingError::PreparedFtsUnavailable);
            }
            for keyword in keywords.tokens() {
                self.push_invalid_if_missing(
                    targets,
                    FilterFieldId::CourseText,
                    keyword,
                    &mut invalid,
                );
            }
        }
        for subject in filters.subjects() {
            self.push_invalid_if_missing(
                targets,
                FilterFieldId::CourseSubject,
                subject.as_str(),
                &mut invalid,
            );
        }
        for level in filters.levels() {
            self.push_invalid_if_missing(
                targets,
                FilterFieldId::CourseLevel,
                level.as_str(),
                &mut invalid,
            );
        }
        for band in filters.course_number_bands() {
            self.push_invalid_if_missing(
                targets,
                FilterFieldId::CourseNumberBand,
                &band.to_string(),
                &mut invalid,
            );
        }
        for core in &filters.core().codes {
            self.push_invalid_if_missing(
                targets,
                FilterFieldId::CourseCoreCode,
                core.as_str(),
                &mut invalid,
            );
        }
        for instructor in filters.instructors() {
            self.push_invalid_if_missing(
                targets,
                FilterFieldId::SectionInstructor,
                instructor.as_str(),
                &mut invalid,
            );
        }
        for location in &filters.meeting_locations().locations {
            self.push_invalid_if_missing(
                targets,
                FilterFieldId::SectionMeetingLocation,
                location.as_str(),
                &mut invalid,
            );
        }
        for exam in filters.exam_codes() {
            self.push_invalid_if_missing(
                targets,
                FilterFieldId::SectionExam,
                exam.as_str(),
                &mut invalid,
            );
        }
        invalid.sort();
        invalid.dedup();
        Ok(invalid)
    }

    fn push_invalid_if_missing(
        &self,
        targets: &[TermCampusKey],
        field: FilterFieldId,
        value: &str,
        invalid: &mut Vec<InvalidDynamicFilterValueV3>,
    ) {
        let normalized = normalize_dynamic_value(field, value);
        let found = targets.iter().any(|target| {
            self.foundation
                .catalogs
                .get(target)
                .map(|entry| entry.dictionary.as_ref())
                .and_then(|dictionary| dictionary.dynamic_values.get(&field))
                .is_some_and(|values| values.contains(&normalized))
        });
        if !found {
            invalid.push(InvalidDynamicFilterValueV3 {
                field,
                value: value.to_owned(),
            });
        }
    }

    fn require_catalog_version(
        &self,
        target: &TermCampusKey,
        content_version: u64,
    ) -> Result<(), PreparedServingError> {
        let catalog = self
            .foundation
            .catalogs
            .get(target)
            .ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))?;
        if catalog.catalog.content_version.get() == content_version {
            Ok(())
        } else {
            Err(PreparedServingError::PublicationChanged)
        }
    }

    fn authoritative_foundation_matches(
        &self,
        storage: &mut OperationalStorage,
        now: time::OffsetDateTime,
        target: Option<&TermCampusKey>,
        cancellation: &PreparedRebuildCancellation,
    ) -> Result<bool, PreparedServingError> {
        let source = &self.foundation.source_generation;
        if let Some(key) = target {
            if self.foundation.unavailable_targets.contains(key) {
                return Ok(false);
            }
            let visible = RutgersTermWindow::at(now, source.scope)?
                .visible_terms()
                .iter()
                .any(|term| term.term() == key.term() && is_product_campus(key.campus().as_str()));
            if visible != source.targets.contains_key(key)
                || scan_fts(storage, Some(key), Some(cancellation), false, |_| Ok(()))?
                    .by_target
                    .get(key)
                    != self.foundation.fts_signature.by_target.get(key)
            {
                return Ok(false);
            }
        } else {
            let visible: BTreeSet<_> = RutgersTermWindow::at(now, source.scope)?
                .visible_terms()
                .iter()
                .flat_map(|term| product_target_keys(term.term()))
                .collect();
            let published = storage.published_discovery_snapshot()?;
            to_catalog_discovery_response_v1(&published, &[], now)?;
            if !self.foundation.fts.healthy()
                || !self.foundation.unavailable_targets.is_empty()
                || visible.iter().ne(source.targets.keys())
                || published.state != source.discovery
                || scan_fts(storage, None, Some(cancellation), false, |_| Ok(()))?
                    != self.foundation.fts_signature
            {
                return Ok(false);
            }
        }
        for (key, expected) in &source.targets {
            if target.is_some_and(|target| target != key) {
                continue;
            }
            if foundation_generation(storage, key)?.catalog != *expected {
                return Ok(false);
            }
            // A retained Catalog may have committed a new Open terminal. Its
            // ticket can clear only when the admitted evidence also matches.
            if let Some(overlay) = self.open.get(key) {
                let state = storage.open_batch_state(key)?;
                if !overlay.matches_batch(state.as_ref()) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

fn materialize_open_evidence_at(
    mut evidence: OpenEvidence,
    now: time::OffsetDateTime,
) -> OpenEvidence {
    let fresh = evidence.evidence.observed_at.is_some()
        && evidence
            .evidence
            .fresh_until
            .is_some_and(|fresh_until| now <= fresh_until);
    if !fresh && evidence.evidence.uncertainty.is_none() {
        evidence.evidence.uncertainty = Some(bcsp_contracts::MatchReasonCode::SourceUnavailable);
    }
    evidence
}

fn build_prepared_dictionary(
    catalog: &NormalizedCatalogV1,
    keyword_fts_values: BTreeSet<String>,
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<PreparedTargetDictionary, PreparedServingError> {
    let keyword_identifier_values = catalog
        .course_groups
        .iter()
        .map(|group| group.key.course_string().as_str().to_owned())
        .collect::<BTreeSet<_>>();
    let mut options = BTreeMap::new();
    for field in [
        FilterOptionsFieldV2::Keyword,
        FilterOptionsFieldV2::CourseNumberBand,
        FilterOptionsFieldV2::CourseLevel,
        FilterOptionsFieldV2::Instructor,
        FilterOptionsFieldV2::MeetingLocation,
        FilterOptionsFieldV2::ExamCode,
    ] {
        check_prepared_rebuild_cancellation(cancellation)?;
        let mut values = if field == FilterOptionsFieldV2::Keyword {
            let mut values = BTreeMap::new();
            for term in &keyword_fts_values {
                let term = term.clone();
                insert_prepared_option(&mut values, term.clone(), term);
            }
            for identifier in &keyword_identifier_values {
                let identifier = identifier.clone();
                insert_prepared_option(&mut values, identifier.clone(), identifier);
            }
            values
        } else {
            crate::query_service::collect_catalog_options(&[catalog], field, None)
        }
        .into_values()
        .collect::<Vec<_>>();
        sort_prepared_options(field, &mut values);
        options.insert(field, Arc::<[FilterOptionV2]>::from(values));
    }

    let mut dynamic_values = BTreeMap::new();
    dynamic_values.insert(
        FilterFieldId::CourseText,
        keyword_fts_values
            .iter()
            .chain(&keyword_identifier_values)
            .map(|value| normalize_dynamic_value(FilterFieldId::CourseText, value))
            .collect(),
    );
    for (option_field, filter_field) in [
        (
            FilterOptionsFieldV2::CourseNumberBand,
            FilterFieldId::CourseNumberBand,
        ),
        (
            FilterOptionsFieldV2::CourseLevel,
            FilterFieldId::CourseLevel,
        ),
        (
            FilterOptionsFieldV2::Instructor,
            FilterFieldId::SectionInstructor,
        ),
        (
            FilterOptionsFieldV2::MeetingLocation,
            FilterFieldId::SectionMeetingLocation,
        ),
        (FilterOptionsFieldV2::ExamCode, FilterFieldId::SectionExam),
    ] {
        dynamic_values.insert(
            filter_field,
            options[&option_field]
                .iter()
                .map(|option| normalize_dynamic_value(filter_field, &option.value))
                .collect(),
        );
    }
    dynamic_values.insert(
        FilterFieldId::CourseSubject,
        catalog
            .course_variants
            .iter()
            .filter_map(|variant| crate::query_service::known_value(&variant.subject_code))
            .map(|value| normalize_dynamic_value(FilterFieldId::CourseSubject, value.as_str()))
            .collect(),
    );
    dynamic_values.insert(
        FilterFieldId::CourseCoreCode,
        catalog
            .course_variants
            .iter()
            .filter_map(|variant| crate::query_service::known_value(&variant.core_codes))
            .flatten()
            .map(|value| normalize_dynamic_value(FilterFieldId::CourseCoreCode, value.as_str()))
            .collect(),
    );
    Ok(PreparedTargetDictionary {
        options,
        dynamic_values,
        keyword_fts_values,
        keyword_identifier_values,
    })
}

fn insert_prepared_option(
    options: &mut BTreeMap<String, FilterOptionV2>,
    value: String,
    label: String,
) {
    crate::query_service::insert_option(options, value, label);
}

fn normalize_dynamic_value(field: FilterFieldId, value: &str) -> String {
    match field {
        // The authoritative subject validator compares canonical contract
        // values case-sensitively; subject codes are digits, so nothing is
        // lost.
        FilterFieldId::CourseSubject => value.to_owned(),
        // Core codes are mixed-case in the Rutgers feed ("AHo", "WCd"), while
        // a request's codes are canonicalized to ASCII uppercase by
        // `NormalizedFilterValuesV1::try_new` and the engine compares them
        // case-insensitively. Both the dictionary and the lookup come through
        // here, so both meet in uppercase; the discovery dictionary keeps the
        // feed's spelling for display.
        FilterFieldId::CourseCoreCode => value.to_ascii_uppercase(),
        // SQLite lower()/NOCASE and Course identifier eq_ignore_ascii_case are
        // ASCII-only; Rust Unicode lowercasing would accept values the
        // reference path rejects.
        FilterFieldId::CourseText => value.to_ascii_lowercase(),
        _ => value.to_lowercase(),
    }
}

fn sort_prepared_options(field: FilterOptionsFieldV2, options: &mut [FilterOptionV2]) {
    if field == FilterOptionsFieldV2::CourseNumberBand {
        options.sort_by_key(|option| option.value.parse::<u32>().unwrap_or(u32::MAX));
    } else {
        options.sort_by(|left, right| {
            left.label
                .to_lowercase()
                .cmp(&right.label.to_lowercase())
                .then_with(|| left.value.cmp(&right.value))
        });
    }
}

fn prepared_dictionary_estimated_bytes(
    dictionary: &PreparedTargetDictionary,
) -> Result<u64, PreparedServingError> {
    let mut bytes = u64::try_from(std::mem::size_of::<PreparedTargetDictionary>())
        .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?;
    for options in dictionary.options.values() {
        bytes = bytes
            .checked_add(
                u64::try_from(options.len())
                    .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?
                    .saturating_mul(
                        u64::try_from(
                            std::mem::size_of::<FilterOptionV2>()
                                + 3 * std::mem::size_of::<usize>(),
                        )
                        .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?,
                    ),
            )
            .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
        for option in options.iter() {
            bytes = bytes
                .checked_add(u64::try_from(option.value.capacity()).unwrap_or(u64::MAX))
                .and_then(|bytes| {
                    bytes.checked_add(u64::try_from(option.label.capacity()).unwrap_or(u64::MAX))
                })
                .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
        }
    }
    for values in dictionary.dynamic_values.values() {
        bytes = bytes
            .checked_add(
                u64::try_from(values.len())
                    .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?
                    .saturating_mul(
                        u64::try_from(
                            std::mem::size_of::<String>() + 3 * std::mem::size_of::<usize>(),
                        )
                        .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?,
                    ),
            )
            .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
        for value in values {
            bytes = bytes
                .checked_add(u64::try_from(value.capacity()).unwrap_or(u64::MAX))
                .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
        }
    }
    for values in [
        &dictionary.keyword_fts_values,
        &dictionary.keyword_identifier_values,
    ] {
        bytes = bytes
            .checked_add(
                u64::try_from(values.len())
                    .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?
                    .saturating_mul(
                        u64::try_from(
                            std::mem::size_of::<String>() + 3 * std::mem::size_of::<usize>(),
                        )
                        .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?,
                    ),
            )
            .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
        for value in values {
            bytes = bytes
                .checked_add(u64::try_from(value.capacity()).unwrap_or(u64::MAX))
                .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
        }
    }
    Ok(bytes)
}

/// One process-local publication cell. Build failures never replace the prior
/// generation, which is the prepared LKG contract.
#[derive(Default)]
pub struct PreparedServingRegistry {
    current: RwLock<Option<Arc<PreparedServingSnapshot>>>,
    rebuild: Mutex<()>,
    dirty: Mutex<PreparedDirtyState>,
    /// Signalled (under `dirty`) on every transition that can open admission
    /// and when the registry closes, so [`Self::snapshot_within`] waiters wake
    /// when the scope can bind a generation. A std Condvar because every
    /// request path is synchronous and already runs on tokio's blocking pool.
    dirty_changed: Condvar,
    /// Set once the rebuild worker is gone. Committed tickets then stay
    /// fail-closed (nothing will clear them), so waiting is pointless:
    /// waiters are released and fail fast instead of sitting out the timeout.
    closed: AtomicBool,
    hits: AtomicU64,
    misses: AtomicU64,
    wait_timeouts: AtomicU64,
    publishes: AtomicU64,
    replacements: AtomicU64,
    evictions: AtomicU64,
}

#[derive(Default)]
struct PreparedDirtyState {
    worker: Option<mpsc::UnboundedSender<PreparedRebuildRequest>>,
    worker_generation: u64,
    commit_revision: u64,
    next_epoch: u64,
    full_epochs: BTreeMap<u64, CatalogTicket>,
    open_epochs: BTreeMap<TermCampusKey, BTreeMap<u64, OpenPhase>>,
    live_snapshots: Vec<Weak<PreparedServingSnapshot>>,
}

impl PreparedDirtyState {
    fn enqueue(
        &self,
        original: &mpsc::UnboundedSender<PreparedRebuildRequest>,
        request: PreparedRebuildRequest,
    ) -> Result<(), PreparedServingError> {
        // An admission obtained before shutdown may commit after a new worker
        // has started. Select its receiver under the same lock as the transition.
        self.worker
            .as_ref()
            .unwrap_or(original)
            .send(request)
            .map_err(|_| PreparedServingError::PublicationWorkerUnavailable)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CatalogScope {
    Discovery,
    Target(TermCampusKey),
    Fts,
}

struct CatalogTicket {
    scope: CatalogScope,
    phase: DirtyPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenPhase {
    Precommit,
    Committed { may_enable_readiness: bool },
}

impl OpenPhase {
    fn committed(&self) -> bool {
        matches!(self, Self::Committed { .. })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PreparedRead {
    Catalog,
    CatalogAndOpen,
    KeywordSearch,
    KeywordDictionary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirtyPhase {
    Precommit,
    Committed,
}

impl PreparedServingRegistry {
    pub fn rebuild_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>, PreparedServingError> {
        self.rebuild
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)
    }

    /// Binds the current generation without waiting: a committed publication
    /// barrier fails the call immediately with
    /// [`PreparedServingError::SnapshotRebuilding`]. Request paths use
    /// [`Self::snapshot_within`]; this zero-wait variant serves rebuilds,
    /// tests and anything that must never park a thread.
    pub fn snapshot(&self) -> Result<PreparedServingBinding, PreparedServingError> {
        self.snapshot_within(Duration::ZERO)
    }

    /// Binds the current generation, waiting up to `timeout` for admission to
    /// open when a committed Full/Open ticket is blocking it.
    ///
    /// The invariant is unchanged: a request is never bound to an overlay a
    /// committed authoritative transaction has superseded. The wait only
    /// turns "fail now" into "fail after `timeout`" -- once the worker clears
    /// the ticket the binding is to the NEW generation, exactly as
    /// [`Self::snapshot`] would return it. A registry with no generation at
    /// all never waits, and a closed registry (worker gone) releases waiters
    /// immediately because nothing will clear the ticket.
    ///
    /// Callers must not hold any lock the rebuild worker needs while waiting.
    pub fn snapshot_within(
        &self,
        timeout: Duration,
    ) -> Result<PreparedServingBinding, PreparedServingError> {
        self.snapshot_for(None, PreparedRead::CatalogAndOpen, timeout)
    }

    /// An omitted target slice covers every target. The dirty lock protects both
    /// admission and the choice of the immutable generation and its Open mask.
    pub(crate) fn snapshot_for(
        &self,
        targets: Option<&[TermCampusKey]>,
        read: PreparedRead,
        timeout: Duration,
    ) -> Result<PreparedServingBinding, PreparedServingError> {
        // Keep the admission guard through the Arc clone. This is the
        // linearization point shared with mark_full_dirty/mark_open_dirty;
        // checking dirty and then dropping it before reading current would
        // allow a new reference to cross a publication barrier.
        let mut dirty = self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        let wait_started = Instant::now();
        loop {
            let current = self
                .current
                .read()
                .map_err(|_| PreparedServingError::RegistryUnavailable)?;
            if !admission_blocked(&dirty, current.as_deref(), targets, read) {
                let snapshot = current
                    .clone()
                    .ok_or(PreparedServingError::SnapshotUnavailable)?;
                let forced_open_unavailable = dirty.open_epochs.keys().cloned().collect();
                self.trace_snapshot_access(true, elapsed_micros_u64(wait_started), false);
                return Ok(PreparedServingBinding {
                    snapshot,
                    forced_open_unavailable,
                });
            }
            if current.is_none() && !timeout.is_zero() {
                self.trace_snapshot_access(false, 0, false);
                return Err(PreparedServingError::SnapshotUnavailable);
            }
            drop(current);
            let remaining = timeout.saturating_sub(wait_started.elapsed());
            let closed = self.closed.load(Ordering::Acquire);
            if remaining.is_zero() || closed {
                self.trace_snapshot_access(
                    false,
                    elapsed_micros_u64(wait_started),
                    !closed && !timeout.is_zero(),
                );
                return Err(PreparedServingError::SnapshotRebuilding);
            }
            dirty = self
                .dirty_changed
                .wait_timeout(dirty, remaining)
                .map_err(|_| PreparedServingError::RegistryUnavailable)?
                .0;
        }
    }

    /// Releases every [`Self::snapshot_within`] waiter and makes later calls
    /// fail fast while a committed ticket blocks admission. Called when the
    /// rebuild worker stops; the last-good generation stays bound for
    /// zero-wait callers. Idempotent.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        // Take the dirty lock before notifying so a waiter that has checked
        // the flag but not yet parked cannot miss the wake-up.
        if let Ok(dirty) = self.dirty.lock() {
            self.dirty_changed.notify_all();
            drop(dirty);
        }
    }

    fn close_worker(&self, generation: u64) {
        if let Ok(mut dirty) = self.dirty.lock()
            && generation == dirty.worker_generation
        {
            dirty.worker = None;
            self.closed.store(true, Ordering::Release);
            self.notify_admission_changed(&dirty);
        }
    }

    fn reopen(&self, sender: &mpsc::UnboundedSender<PreparedRebuildRequest>) -> u64 {
        let Ok(mut dirty) = self.dirty.lock() else {
            return 0;
        };
        dirty.worker_generation = dirty
            .worker_generation
            .checked_add(1)
            .expect("worker generation exhausted");
        if let Some(previous) = dirty.worker.replace(sender.clone()) {
            let _ = previous.send(PreparedRebuildRequest::Shutdown);
        }
        for (&epoch, ticket) in &dirty.full_epochs {
            if ticket.phase == DirtyPhase::Committed {
                let _ = sender.send(PreparedRebuildRequest::Full(epoch));
            }
        }
        for (target, epochs) in &dirty.open_epochs {
            for (&epoch, &phase) in epochs {
                if phase.committed() {
                    let _ = sender.send(PreparedRebuildRequest::Open(target.clone(), epoch));
                }
            }
        }
        self.closed.store(false, Ordering::Release);
        dirty.worker_generation
    }

    /// Number of [`Self::snapshot_within`] calls that gave up after waiting
    /// their full timeout. A rising count means the rebuild window is longer
    /// than the request admission wait.
    pub fn snapshot_wait_timeouts(&self) -> u64 {
        self.wait_timeouts.load(Ordering::Relaxed)
    }

    /// Wakes waiters after a transition that may have opened admission. Must
    /// be called while `dirty` is held so the wake-up cannot be lost.
    fn notify_admission_changed(&self, _dirty: &PreparedDirtyState) {
        self.dirty_changed.notify_all();
    }

    fn snapshot_for_rebuild(&self) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError> {
        self.current
            .read()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?
            .clone()
            .ok_or(PreparedServingError::SnapshotUnavailable)
    }

    fn trace_snapshot_access(&self, hit: bool, waited_us: u64, wait_timed_out: bool) {
        let (hits, misses) = if hit {
            (
                self.hits.fetch_add(1, Ordering::Relaxed).saturating_add(1),
                self.misses.load(Ordering::Relaxed),
            )
        } else {
            (
                self.hits.load(Ordering::Relaxed),
                self.misses
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1),
            )
        };
        let wait_timeouts = if wait_timed_out {
            self.wait_timeouts
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1)
        } else {
            self.wait_timeouts.load(Ordering::Relaxed)
        };
        tracing::debug!(
            target: "bcsp_prepared_serving",
            phase = "prepared_snapshot_access",
            hit,
            hits,
            misses,
            waited_us,
            wait_timed_out,
            wait_timeouts,
            publishes = self.publishes.load(Ordering::Relaxed),
            replacements = self.replacements.load(Ordering::Relaxed),
            evictions = self.evictions.load(Ordering::Relaxed),
            capacity = 1_u8,
        );
    }

    fn mark_full_dirty(&self, target: Option<TermCampusKey>) -> Result<u64, PreparedServingError> {
        let mut dirty = self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        let epoch = next_dirty_epoch(&mut dirty);
        dirty.full_epochs.insert(
            epoch,
            CatalogTicket {
                scope: target.map_or(CatalogScope::Discovery, CatalogScope::Target),
                phase: DirtyPhase::Precommit,
            },
        );
        Ok(epoch)
    }

    fn commit_full_dirty(
        &self,
        epoch: u64,
        sender: &mpsc::UnboundedSender<PreparedRebuildRequest>,
    ) -> Result<(), PreparedServingError> {
        let mut dirty = self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        let ticket = dirty
            .full_epochs
            .get_mut(&epoch)
            .ok_or(PreparedServingError::PublicationBarrierUnavailable)?;
        ticket.phase = DirtyPhase::Committed;
        dirty.commit_revision = dirty
            .commit_revision
            .checked_add(1)
            .expect("commit revision exhausted");
        dirty.enqueue(sender, PreparedRebuildRequest::Full(epoch))
    }

    fn rollback_full_dirty(&self, epoch: u64) {
        if let Ok(mut dirty) = self.dirty.lock()
            && dirty
                .full_epochs
                .get(&epoch)
                .is_some_and(|ticket| ticket.phase == DirtyPhase::Precommit)
        {
            dirty.full_epochs.remove(&epoch);
            self.notify_admission_changed(&dirty);
        }
    }

    fn mark_open_dirty(
        &self,
        target: &TermCampusKey,
    ) -> Result<OpenDirtyAdmission, PreparedServingError> {
        let mut dirty = self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        let epoch = next_dirty_epoch(&mut dirty);
        dirty
            .open_epochs
            .entry(target.clone())
            .or_default()
            .insert(epoch, OpenPhase::Precommit);
        Ok(OpenDirtyAdmission { epoch })
    }

    fn commit_open_dirty(
        &self,
        target: &TermCampusKey,
        epoch: u64,
        may_enable_readiness: bool,
        sender: &mpsc::UnboundedSender<PreparedRebuildRequest>,
    ) -> Result<(), PreparedServingError> {
        let mut dirty = self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        let phase = dirty
            .open_epochs
            .get_mut(target)
            .and_then(|epochs| epochs.get_mut(&epoch))
            .ok_or(PreparedServingError::PublicationBarrierUnavailable)?;
        *phase = OpenPhase::Committed {
            may_enable_readiness,
        };
        dirty.commit_revision = dirty
            .commit_revision
            .checked_add(1)
            .expect("commit revision exhausted");
        dirty.enqueue(sender, PreparedRebuildRequest::Open(target.clone(), epoch))
    }

    fn convert_full_dirty_to_open(
        &self,
        full_epoch: u64,
        target: &TermCampusKey,
        sender: &mpsc::UnboundedSender<PreparedRebuildRequest>,
    ) -> Result<(), PreparedServingError> {
        let mut dirty = self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        dirty.commit_revision = dirty
            .commit_revision
            .checked_add(1)
            .expect("commit revision exhausted");
        let ticket = dirty
            .full_epochs
            .get_mut(&full_epoch)
            .ok_or(PreparedServingError::PublicationBarrierUnavailable)?;
        if ticket.phase != DirtyPhase::Precommit
            || matches!(&ticket.scope, CatalogScope::Target(key) if key != target)
        {
            // A committed DB terminal with an ambiguous target needs a global rebuild.
            ticket.scope = CatalogScope::Discovery;
            ticket.phase = DirtyPhase::Committed;
            return dirty.enqueue(sender, PreparedRebuildRequest::Full(full_epoch));
        }
        dirty.full_epochs.remove(&full_epoch);
        let open_epoch = next_dirty_epoch(&mut dirty);
        dirty.open_epochs.entry(target.clone()).or_default().insert(
            open_epoch,
            OpenPhase::Committed {
                may_enable_readiness: false,
            },
        );
        // Readers of Catalog-only data may now bind the current generation.
        self.notify_admission_changed(&dirty);
        dirty.enqueue(
            sender,
            PreparedRebuildRequest::Open(target.clone(), open_epoch),
        )
    }

    fn rollback_open_dirty(&self, target: &TermCampusKey, admission: OpenDirtyAdmission) {
        let Ok(mut dirty) = self.dirty.lock() else {
            return;
        };
        if dirty
            .open_epochs
            .get(target)
            .and_then(|epochs| epochs.get(&admission.epoch))
            == Some(&OpenPhase::Precommit)
            && let Some(epochs) = dirty.open_epochs.get_mut(target)
        {
            epochs.remove(&admission.epoch);
            if epochs.is_empty() {
                dirty.open_epochs.remove(target);
            }
            self.notify_admission_changed(&dirty);
        }
    }

    // Failed first attempts leave no prepared Open overlay to refresh. Retire
    // exactly those receipts without promoting them to Catalog publications.
    fn retire_inactive_open(
        &self,
        executed: &mut BTreeMap<TermCampusKey, BTreeSet<u64>>,
        generation: u64,
    ) {
        let Ok(mut dirty) = self.dirty.lock() else {
            return;
        };
        if dirty.worker_generation != generation {
            return;
        }
        let Ok(current) = self.current.read() else {
            return;
        };
        executed.retain(|target, ids| {
            let Some(active) = dirty.open_epochs.get_mut(target) else {
                return false;
            };
            ids.retain(|id| {
                if active.get(id)
                    == Some(&OpenPhase::Committed {
                        may_enable_readiness: false,
                    })
                    && current
                        .as_ref()
                        .is_none_or(|snapshot| !snapshot.is_ready(target))
                {
                    active.remove(id);
                }
                active.get(id).is_some_and(OpenPhase::committed)
            });
            if active.is_empty() {
                dirty.open_epochs.remove(target);
            }
            !ids.is_empty()
        });
        self.notify_admission_changed(&dirty);
    }

    #[cfg(test)]
    fn clear_full_tickets(&self, completed: &BTreeSet<u64>) {
        if let Ok(mut dirty) = self.dirty.lock() {
            dirty.full_epochs.retain(|epoch, ticket| {
                !completed.contains(epoch) || ticket.phase == DirtyPhase::Precommit
            });
            self.notify_admission_changed(&dirty);
        }
    }

    fn clear_open_tickets(
        &self,
        target: &TermCampusKey,
        completed: &BTreeSet<u64>,
        generation: Option<u64>,
    ) {
        if let Ok(mut dirty) = self.dirty.lock()
            && generation.is_none_or(|id| id == dirty.worker_generation)
            && let Some(epochs) = dirty.open_epochs.get_mut(target)
        {
            epochs.retain(|epoch, phase| {
                !completed.contains(epoch) || *phase == OpenPhase::Precommit
            });
            if epochs.is_empty() {
                dirty.open_epochs.remove(target);
            }
            self.notify_admission_changed(&dirty);
        }
    }

    fn promote_open_tickets_to_full(
        &self,
        executed: &BTreeMap<TermCampusKey, BTreeSet<u64>>,
    ) -> Result<BTreeSet<u64>, PreparedServingError> {
        let mut dirty = self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        for (target, epochs) in executed {
            let active = dirty
                .open_epochs
                .get(target)
                .ok_or(PreparedServingError::PublicationBarrierUnavailable)?;
            if epochs
                .iter()
                .any(|epoch| !active.get(epoch).is_some_and(OpenPhase::committed))
            {
                return Err(PreparedServingError::PublicationBarrierUnavailable);
            }
        }
        let mut promoted = BTreeSet::new();
        for (target, epochs) in executed {
            if let Some(active) = dirty.open_epochs.get_mut(target) {
                active.retain(|epoch, _| !epochs.contains(epoch));
                if active.is_empty() {
                    dirty.open_epochs.remove(target);
                }
            }
            for &epoch in epochs {
                dirty.full_epochs.insert(
                    epoch,
                    CatalogTicket {
                        scope: CatalogScope::Target(target.clone()),
                        phase: DirtyPhase::Committed,
                    },
                );
                promoted.insert(epoch);
            }
        }
        if let Some(active) = &dirty.worker {
            for &epoch in &promoted {
                active
                    .send(PreparedRebuildRequest::Full(epoch))
                    .map_err(|_| PreparedServingError::PublicationWorkerUnavailable)?;
            }
        }
        // The promoted targets remain gated for Catalog and Open reads.
        self.notify_admission_changed(&dirty);
        Ok(promoted)
    }

    pub fn publish_if_unchanged(
        &self,
        expected: Option<&Arc<PreparedServingSnapshot>>,
        snapshot: PreparedServingSnapshot,
    ) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError> {
        self.publish_checked(expected, snapshot, None, None)
    }

    fn commit_revision(&self) -> Result<u64, PreparedServingError> {
        Ok(self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?
            .commit_revision)
    }

    fn publish_checked(
        &self,
        expected: Option<&Arc<PreparedServingSnapshot>>,
        snapshot: PreparedServingSnapshot,
        revision: Option<u64>,
        worker: Option<WorkerBuild<'_>>,
    ) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError> {
        ensure_prepared_resident_budget(snapshot.resident_estimated_bytes)?;
        let mut dirty = self
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        if revision.is_some_and(|value| value != dirty.commit_revision) {
            return Err(PreparedServingError::PublicationChanged);
        }
        if worker.is_some_and(|w| {
            w.generation != dirty.worker_generation || self.closed.load(Ordering::Acquire)
        }) {
            return Err(PreparedServingError::SupersededBuild);
        }
        let publish_started = Instant::now();
        let snapshot = Arc::new(snapshot);
        let mut current = self
            .current
            .write()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        let unchanged = match (&*current, expected) {
            (None, None) => true,
            (Some(current), Some(expected)) => Arc::ptr_eq(current, expected),
            (None, Some(_)) | (Some(_), None) => false,
        };
        if !unchanged {
            return Err(PreparedServingError::SupersededBuild);
        }
        // Bind the verified selector, install every outstanding recovery gate
        // and retire only receipts included in this build, all under dirty.
        let failed = &snapshot.foundation.unavailable_targets;
        let scopes = failed
            .iter()
            .cloned()
            .map(CatalogScope::Target)
            .chain((!snapshot.foundation.fts.healthy()).then_some(CatalogScope::Fts));
        for scope in scopes {
            if dirty
                .full_epochs
                .values()
                .any(|ticket| ticket.phase == DirtyPhase::Committed && ticket.scope == scope)
            {
                continue;
            }
            let epoch = next_dirty_epoch(&mut dirty);
            dirty.full_epochs.insert(
                epoch,
                CatalogTicket {
                    scope,
                    phase: DirtyPhase::Committed,
                },
            );
            dirty
                .worker
                .as_ref()
                .ok_or(PreparedServingError::PublicationWorkerUnavailable)?
                .send(PreparedRebuildRequest::Full(epoch))
                .map_err(|_| PreparedServingError::PublicationWorkerUnavailable)?;
        }
        if let Some(executed) = worker.and_then(|w| w.full_epochs) {
            dirty.full_epochs.retain(|id, ticket| {
                !executed.contains(id)
                    || ticket.phase == DirtyPhase::Precommit
                    || match &ticket.scope {
                        CatalogScope::Discovery => false,
                        CatalogScope::Target(key) => failed.contains(key),
                        CatalogScope::Fts => !snapshot.foundation.fts.healthy(),
                    }
            });
        }
        let mut live = Vec::new();
        dirty.live_snapshots.retain(|weak| {
            if let Some(previous) = weak.upgrade() {
                live.push(previous);
                true
            } else {
                false
            }
        });
        dirty.live_snapshots.push(Arc::downgrade(&snapshot));
        let replacing = current.is_some();
        let changed_foundation = current
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(&old.foundation, &snapshot.foundation));
        *current = Some(Arc::clone(&snapshot));
        if changed_foundation {
            self.notify_admission_changed(&dirty);
        }
        drop(current);
        drop(dirty);
        let peak = live_resident_peak(
            std::iter::once(snapshot.as_ref()).chain(live.iter().map(Arc::as_ref)),
        );
        let high_watermark = PREPARED_RESIDENT_HIGH_WATERMARK
            .fetch_max(peak, Ordering::Relaxed)
            .max(peak);
        let publishes = self
            .publishes
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let replacements = if replacing {
            self.replacements
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1)
        } else {
            self.replacements.load(Ordering::Relaxed)
        };
        let evictions = if replacing {
            self.evictions
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1)
        } else {
            self.evictions.load(Ordering::Relaxed)
        };
        tracing::info!(
            target: "bcsp_prepared_serving",
            phase = "prepared_snapshot_publish",
            elapsed_us = u64::try_from(publish_started.elapsed().as_micros()).unwrap_or(u64::MAX),
            publishes,
            replacements,
            evictions,
            replaced = replacing,
            replacement_peak_estimated_bytes = peak,
            resident_high_watermark = high_watermark,
            capacity = 1_u8,
            foundation_resident_estimated_bytes = snapshot.foundation.resident_estimated_bytes,
            snapshot_resident_estimated_bytes = snapshot.resident_estimated_bytes,
            fts_index_bytes = snapshot.foundation.fts.index_bytes,
            sqlite_cache_budget_bytes = PREPARED_SQLITE_CACHE_BYTE_BUDGET,
            aggregate_resident_budget_bytes = PREPARED_AGGREGATE_RESIDENT_BYTE_BUDGET,
        );
        Ok(snapshot)
    }
}

#[derive(Clone, Copy)]
struct WorkerBuild<'a> {
    generation: u64,
    full_epochs: Option<&'a BTreeSet<u64>>,
}

struct OpenDirtyAdmission {
    epoch: u64,
}

fn next_dirty_epoch(dirty: &mut PreparedDirtyState) -> u64 {
    dirty.next_epoch = dirty.next_epoch.saturating_add(1).max(1);
    dirty.next_epoch
}

fn admission_blocked(
    dirty: &PreparedDirtyState,
    current: Option<&PreparedServingSnapshot>,
    targets: Option<&[TermCampusKey]>,
    read: PreparedRead,
) -> bool {
    let includes = |target: &TermCampusKey| targets.is_none_or(|scope| scope.contains(target));
    let reads_open = matches!(
        read,
        PreparedRead::KeywordSearch | PreparedRead::CatalogAndOpen
    );
    dirty
        .full_epochs
        .values()
        .any(|ticket| match &ticket.scope {
            CatalogScope::Discovery => true,
            CatalogScope::Target(target) => {
                includes(target)
                    || (read == PreparedRead::KeywordSearch
                        && ticket.phase == DirtyPhase::Committed)
            }
            CatalogScope::Fts => {
                matches!(
                    read,
                    PreparedRead::KeywordDictionary | PreparedRead::KeywordSearch
                ) || (targets.is_none() && reads_open)
            }
        })
        || dirty.open_epochs.iter().any(|(target, epochs)| {
            includes(target)
                && epochs.values().any(|phase| match phase {
                    OpenPhase::Precommit => false,
                    OpenPhase::Committed {
                        may_enable_readiness,
                    } => {
                        reads_open
                            || (*may_enable_readiness
                                && current.is_none_or(|snapshot| !snapshot.is_ready(target)))
                    }
                })
        })
}

fn elapsed_micros_u64(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Serializes and publishes one full Catalog/FTS generation from an
/// independent read-only SQLite connection whenever the store is file-backed.
pub fn rebuild_prepared_serving_from_access<S, C, P>(
    storage_access: &S,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    service_runtime: ServiceRuntimeV1,
    registry: &PreparedServingRegistry,
) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError>
where
    S: crate::ProductStorageAccess,
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    rebuild_prepared_serving_from_access_inner(
        storage_access,
        runtime,
        open_runtime,
        service_runtime,
        registry,
        None,
        None,
    )
}

fn rebuild_prepared_serving_from_access_with_cancellation<S, C, P>(
    storage_access: &S,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    service_runtime: ServiceRuntimeV1,
    registry: &PreparedServingRegistry,
    cancellation: &PreparedRebuildCancellation,
    worker: WorkerBuild<'_>,
) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError>
where
    S: crate::ProductStorageAccess,
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    rebuild_prepared_serving_from_access_inner(
        storage_access,
        runtime,
        open_runtime,
        service_runtime,
        registry,
        Some(cancellation),
        Some(worker),
    )
}

fn rebuild_prepared_serving_from_access_inner<S, C, P>(
    storage_access: &S,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    service_runtime: ServiceRuntimeV1,
    registry: &PreparedServingRegistry,
    cancellation: Option<&PreparedRebuildCancellation>,
    worker: Option<WorkerBuild<'_>>,
) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError>
where
    S: crate::ProductStorageAccess,
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    check_prepared_rebuild_cancellation(cancellation)?;
    let revision = registry.commit_revision()?;
    let rebuild = registry.rebuild_guard()?;
    let expected = registry.snapshot_for_rebuild().ok();
    check_prepared_rebuild_cancellation(cancellation)?;
    let mut storage = storage_access
        .lock_operational()
        .map_err(|_| PreparedServingError::StorageAccessUnavailable)?;
    let reader = storage.open_prepared_snapshot_reader()?;
    let snapshot = if let Some(mut reader) = reader {
        drop(storage);
        build_prepared_serving_snapshot_inner(
            &mut reader,
            runtime,
            open_runtime,
            service_runtime,
            expected
                .as_deref()
                .map(|snapshot| snapshot.foundation.as_ref()),
            cancellation,
            worker.is_some(),
        )?
    } else {
        let built = build_prepared_serving_snapshot_inner(
            &mut storage,
            runtime,
            open_runtime,
            service_runtime,
            expected
                .as_deref()
                .map(|snapshot| snapshot.foundation.as_ref()),
            cancellation,
            worker.is_some(),
        )?;
        drop(storage);
        built
    };
    check_prepared_rebuild_cancellation(cancellation)?;
    drop(rebuild);
    registry.publish_checked(expected.as_ref(), snapshot, Some(revision), worker)
}

/// Serializes and publishes a lightweight Open-only generation. The Catalog
/// foundation and full FTS corpus are shared by `Arc` and are never rebuilt.
pub fn rebuild_prepared_open_from_access<S, C, P>(
    storage_access: &S,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    targets: &[TermCampusKey],
    registry: &PreparedServingRegistry,
) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError>
where
    S: crate::ProductStorageAccess,
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    rebuild_prepared_open_from_access_inner(
        storage_access,
        runtime,
        open_runtime,
        targets,
        registry,
        None,
        None,
    )
}

fn rebuild_prepared_open_from_access_with_cancellation<S, C, P>(
    storage_access: &S,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    targets: &[TermCampusKey],
    registry: &PreparedServingRegistry,
    cancellation: &PreparedRebuildCancellation,
    generation: u64,
) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError>
where
    S: crate::ProductStorageAccess,
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    rebuild_prepared_open_from_access_inner(
        storage_access,
        runtime,
        open_runtime,
        targets,
        registry,
        Some(cancellation),
        Some(generation),
    )
}

fn rebuild_prepared_open_from_access_inner<S, C, P>(
    storage_access: &S,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    targets: &[TermCampusKey],
    registry: &PreparedServingRegistry,
    cancellation: Option<&PreparedRebuildCancellation>,
    generation: Option<u64>,
) -> Result<Arc<PreparedServingSnapshot>, PreparedServingError>
where
    S: crate::ProductStorageAccess,
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    check_prepared_rebuild_cancellation(cancellation)?;
    let rebuild = registry.rebuild_guard()?;
    let expected = registry.snapshot_for_rebuild()?;
    check_prepared_rebuild_cancellation(cancellation)?;
    let mut storage = storage_access
        .lock_operational()
        .map_err(|_| PreparedServingError::StorageAccessUnavailable)?;
    let reader = storage.open_prepared_snapshot_reader()?;
    let snapshot = if let Some(mut reader) = reader {
        drop(storage);
        rebuild_prepared_open_overlay(&mut reader, runtime, open_runtime, &expected, targets)?
    } else {
        let built =
            rebuild_prepared_open_overlay(&mut storage, runtime, open_runtime, &expected, targets)?;
        drop(storage);
        built
    };
    check_prepared_rebuild_cancellation(cancellation)?;
    drop(rebuild);
    registry.publish_checked(
        Some(&expected),
        snapshot,
        None,
        generation.map(|generation| WorkerBuild {
            generation,
            full_epochs: None,
        }),
    )
}

fn check_prepared_rebuild_cancellation(
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<(), PreparedServingError> {
    cancellation.map_or(Ok(()), PreparedRebuildCancellation::check)
}

/// Separately verify each committed scope after a failed build. A failure on
/// one target must not keep another unchanged publication ticket pending.
fn clear_unchanged_full_tickets<S: crate::ProductStorageAccess>(
    storage_access: &S,
    registry: &PreparedServingRegistry,
    epochs: &BTreeSet<u64>,
    now: time::OffsetDateTime,
    generation: u64,
    cancellation: &PreparedRebuildCancellation,
) -> Result<BTreeSet<u64>, PreparedServingError> {
    let (snapshot, tickets, revision) = {
        let dirty = registry
            .dirty
            .lock()
            .map_err(|_| PreparedServingError::RegistryUnavailable)?;
        if dirty.worker_generation != generation {
            return Ok(BTreeSet::new());
        }
        let snapshot = registry.snapshot_for_rebuild()?;
        let mut tickets = BTreeMap::<CatalogScope, BTreeSet<u64>>::new();
        for epoch in epochs {
            if let Some(ticket) = dirty.full_epochs.get(epoch)
                && ticket.phase == DirtyPhase::Committed
            {
                tickets
                    .entry(ticket.scope.clone())
                    .or_default()
                    .insert(*epoch);
            }
        }
        (snapshot, tickets, dirty.commit_revision)
    };
    let verify = |storage: &mut OperationalStorage| {
        let mut verified = BTreeSet::new();
        for (scope, ids) in tickets {
            let target = match &scope {
                CatalogScope::Discovery => None,
                CatalogScope::Target(key) => Some(key),
                CatalogScope::Fts => continue,
            };
            if snapshot
                .authoritative_foundation_matches(storage, now, target, cancellation)
                .unwrap_or(false)
            {
                verified.extend(ids);
            }
        }
        verified
    };
    let mut storage = storage_access
        .lock_operational()
        .map_err(|_| PreparedServingError::StorageAccessUnavailable)?;
    let verified = if let Some(mut reader) = storage.open_prepared_snapshot_reader()? {
        drop(storage);
        verify(&mut reader)
    } else {
        let verified = verify(&mut storage);
        drop(storage);
        verified
    };
    let mut dirty = registry
        .dirty
        .lock()
        .map_err(|_| PreparedServingError::RegistryUnavailable)?;
    let current = registry
        .current
        .read()
        .map_err(|_| PreparedServingError::RegistryUnavailable)?;
    if dirty.worker_generation != generation
        || dirty.commit_revision != revision
        || registry.closed.load(Ordering::Acquire)
        || !current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &snapshot))
    {
        return Ok(BTreeSet::new());
    }
    for epoch in &verified {
        dirty.full_epochs.remove(epoch);
    }
    registry.notify_admission_changed(&dirty);
    Ok(verified)
}

/// Builds a cold generation and rechecks the authoritative inputs before returning.
/// File-backed rebuilds use a dedicated read-only connection.
pub fn build_prepared_serving_snapshot<C, P>(
    storage: &mut OperationalStorage,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    service_runtime: ServiceRuntimeV1,
) -> Result<PreparedServingSnapshot, PreparedServingError>
where
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    build_prepared_serving_snapshot_inner(
        storage,
        runtime,
        open_runtime,
        service_runtime,
        None,
        None,
        false,
    )
}

fn build_prepared_serving_snapshot_inner<C, P>(
    storage: &mut OperationalStorage,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    service_runtime: ServiceRuntimeV1,
    base: Option<&PreparedCatalogFoundation>,
    cancellation: Option<&PreparedRebuildCancellation>,
    isolate: bool,
) -> Result<PreparedServingSnapshot, PreparedServingError>
where
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    check_prepared_rebuild_cancellation(cancellation)?;
    let build_started = Instant::now();
    let now = runtime.now();
    let policy = runtime.refresh_policy()?;
    let scope = match service_runtime {
        ServiceRuntimeV1::Local => RutgersTermWindowScope::Local,
        ServiceRuntimeV1::Public => RutgersTermWindowScope::Public,
    };
    let window = RutgersTermWindow::at(now, scope)?;
    let allowed_targets = window
        .visible_terms()
        .iter()
        .flat_map(|term| product_target_keys(term.term()))
        .collect::<BTreeSet<_>>();

    let published_discovery = storage.published_discovery_snapshot()?;
    let selector = to_catalog_discovery_response_v1(&published_discovery, &[], now)?;
    let discovered_targets = selector
        .targets
        .iter()
        .map(|target| target.key.clone())
        .filter(|target| {
            allowed_targets.contains(target) && is_product_campus(target.campus().as_str())
        })
        .collect::<BTreeSet<_>>();

    let mut target_generations = BTreeMap::new();
    let mut unavailable_targets = BTreeSet::new();
    for target in &allowed_targets {
        check_prepared_rebuild_cancellation(cancellation)?;
        if let Some(generation) = target_result(
            foundation_generation(storage, target),
            target,
            isolate,
            &mut unavailable_targets,
        )? {
            target_generations.insert(target.clone(), generation);
        }
    }
    let (fts, initial_scan) =
        prepare_immutable_fts(storage, base.map(|old| &old.fts), isolate, cancellation)?;
    let mut fts_failed_targets = initial_scan
        .as_ref()
        .map(|report| report.failed_targets.clone())
        .unwrap_or_default();
    // An incomplete scan cannot clear a prior FTS failure. Catalog and Open
    // failures are checked independently against this generation's data.
    if isolate
        && initial_scan
            .as_ref()
            .is_none_or(|report| report.has_unassigned_rows)
        && let Some(old) = base
    {
        fts_failed_targets.extend(old.fts_failed_targets.iter().cloned());
    }
    unavailable_targets.extend(fts_failed_targets.iter().cloned());
    let fts_signature = if let Some(report) = &initial_scan {
        report.signatures.clone()
    } else {
        CourseFtsSignatures {
            corpus: bcsp_operational_storage::CourseFtsCorpusSignature {
                row_count: 0,
                document_bytes: 0,
                sha256: String::new(),
            },
            by_target: BTreeMap::new(),
        }
    };
    tracing::debug!(target: "bcsp_performance", phase = "prepared_fts_index_ready");
    let mut catalogs = BTreeMap::new();
    let mut discovery_catalogs = Vec::new();
    let mut reuse_discovery = BTreeSet::new();
    let mut catalog_json_bytes = 0_u64;
    let mut dictionary_estimated_bytes = 0_u64;
    // A selector-supplied subject takes precedence over its Catalog label.
    // If the selector drops that code, recover the previously hidden Catalog label.
    let selector_subjects: BTreeSet<_> = selector
        .subjects
        .iter()
        .map(|s| (&s.target, &s.code))
        .collect();
    let lost_subjects: BTreeSet<_> = base
        .into_iter()
        .flat_map(|base| &base.discovery.subjects)
        .filter(|s| {
            matches!(s.provenance, CatalogSubjectProvenanceV1::Discovery { .. })
                && !selector_subjects.contains(&(&s.target, &s.code))
        })
        .map(|s| &s.target)
        .collect();
    for (target, generation) in &target_generations {
        check_prepared_rebuild_cancellation(cancellation)?;
        if !generation.catalog.ready || unavailable_targets.contains(target) {
            continue;
        }
        let previous = base
            .filter(|old| {
                old.source_generation
                    .targets
                    .get(target)
                    .is_some_and(|previous| previous.same_content(&generation.catalog))
            })
            .and_then(|old| old.catalogs.get(target).map(|entry| (old, entry)));
        let mut build_target = || -> Result<PreparedTargetCatalog, PreparedServingError> {
            let selected = discovered_targets.contains(target);
            let same_terms = base.is_some_and(|old| {
                old.fts.healthy() == fts.healthy()
                    && old.fts_signature.by_target.get(target)
                        == fts_signature.by_target.get(target)
            });
            let (catalog, bytes) = if let Some((old, entry)) = previous {
                if selected {
                    if old.discovered_targets.contains(target) && !lost_subjects.contains(target) {
                        reuse_discovery.insert(target.clone());
                    } else {
                        discovery_catalogs.push(load_prepared_catalog(storage, target)?);
                    }
                }
                let (catalog, bytes) = entry.with_publication(generation)?;
                if same_terms {
                    return Ok(PreparedTargetCatalog {
                        catalog,
                        catalog_json_bytes: bytes,
                        ..entry.clone()
                    });
                }
                (catalog, bytes)
            } else {
                let published = load_prepared_catalog(storage, target)?;
                let catalog = Arc::new(to_normalized_catalog_v1(&published)?);
                let bytes = serialized_bytes(catalog.as_ref())?;
                if selected {
                    discovery_catalogs.push(published);
                }
                (catalog, bytes)
            };
            let terms = if fts.healthy() {
                fts.term_set(target, catalog.content_version.get())?
            } else {
                BTreeSet::new()
            };
            PreparedTargetCatalog::build(catalog, bytes, terms, cancellation)
        };
        let Some(entry) = target_result(build_target(), target, isolate, &mut unavailable_targets)?
        else {
            reuse_discovery.remove(target);
            continue;
        };
        catalog_json_bytes = catalog_json_bytes
            .checked_add(entry.catalog_json_bytes)
            .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
        dictionary_estimated_bytes = dictionary_estimated_bytes
            .checked_add(entry.dictionary_estimated_bytes)
            .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
        ensure_prepared_resident_budget(
            catalog_json_bytes
                .checked_mul(4)
                .and_then(|bytes| bytes.checked_add(dictionary_estimated_bytes))
                .ok_or(PreparedServingError::StoredIntegerOutOfRange)?,
        )?;
        catalogs.insert(target.clone(), entry);
    }
    discovery_catalogs.retain(|raw| catalogs.contains_key(&raw.target));
    let mut discovery = if discovery_catalogs.is_empty() {
        selector
    } else {
        match to_catalog_discovery_response_v1(&published_discovery, &discovery_catalogs, now) {
            Ok(projection) => projection,
            Err(_) if isolate => {
                // Attribute a failed dictionary projection to its own published Catalog.
                let mut valid = Vec::new();
                for raw in std::mem::take(&mut discovery_catalogs) {
                    let projection = to_catalog_discovery_response_v1(
                        &published_discovery,
                        std::slice::from_ref(&raw),
                        now,
                    );
                    if target_result(
                        projection.map_err(Into::into),
                        &raw.target,
                        true,
                        &mut unavailable_targets,
                    )?
                    .is_some()
                    {
                        valid.push(raw);
                    } else if let Some(entry) = catalogs.remove(&raw.target) {
                        catalog_json_bytes -= entry.catalog_json_bytes;
                        dictionary_estimated_bytes -= entry.dictionary_estimated_bytes;
                    }
                }
                to_catalog_discovery_response_v1(&published_discovery, &valid, now)?
            }
            Err(error) => return Err(error.into()),
        }
    };
    drop(discovery_catalogs);
    discovery
        .subjects
        .retain(|subject| catalogs.contains_key(&subject.target));
    if let Some(base) = base.filter(|_| !reuse_discovery.is_empty()) {
        merge_reused_discovery(&mut discovery, &base.discovery, &reuse_discovery, &catalogs);
    }

    let mut query_corpora = match build_prepared_query_corpora(&catalogs, base, cancellation) {
        Err(error @ PreparedServingError::Corpus(_)) if isolate => {
            let mut removed = Vec::new();
            for (target, entry) in &catalogs {
                check_prepared_rebuild_cancellation(cancellation)?;
                let validation = bcsp_query::CatalogCorpus::try_new(std::slice::from_ref(
                    entry.catalog.as_ref(),
                ));
                if target_result(
                    validation.map_err(Into::into),
                    target,
                    true,
                    &mut unavailable_targets,
                )?
                .is_none()
                {
                    removed.push(target.clone());
                }
            }
            if removed.is_empty() {
                return Err(error);
            }
            for target in removed {
                catalogs.remove(&target);
            }
            build_prepared_query_corpora(&catalogs, base, cancellation)?
        }
        result => result?,
    };
    let mut open = BTreeMap::new();
    for (target, entry) in &catalogs {
        check_prepared_rebuild_cancellation(cancellation)?;
        let corpus = &query_corpora[target.term().as_str()];
        let overlay = project_prepared_open_overlay(
            storage,
            runtime,
            open_runtime,
            policy,
            target,
            &entry.catalog,
            corpus,
        );
        if let Some(overlay) = target_result(overlay, target, isolate, &mut unavailable_targets)? {
            open.insert(target.clone(), overlay);
        }
    }
    if open.len() != catalogs.len() {
        catalogs.retain(|key, _| open.contains_key(key));
        query_corpora = build_prepared_query_corpora(&catalogs, base, cancellation)?;
    }
    discovery.targets.retain(|target| {
        discovered_targets.contains(&target.key) && !unavailable_targets.contains(&target.key)
    });
    if !unavailable_targets.is_empty() {
        discovery
            .subjects
            .retain(|subject| catalogs.contains_key(&subject.target));
        discovery
            .core_code_dictionaries
            .retain(|dict| catalogs.contains_key(&dict.target));
        // Each subset is bounded by the checked totals accumulated above.
        catalog_json_bytes = catalogs
            .values()
            .map(|entry| entry.catalog_json_bytes)
            .sum();
        dictionary_estimated_bytes = catalogs
            .values()
            .map(|entry| entry.dictionary_estimated_bytes)
            .sum();
    }
    let source_generation = FoundationSourceGeneration {
        scope,
        discovery: published_discovery.state.clone(),
        targets: target_generations
            .iter()
            .map(|(key, state)| (key.clone(), state.catalog.clone()))
            .collect(),
    };
    let catalog_estimated_bytes = catalog_json_bytes
        .checked_mul(4)
        .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
    check_prepared_rebuild_cancellation(cancellation)?;
    let query_index_estimated_bytes = prepared_query_index_estimated_bytes(&query_corpora);
    let open_index_estimated_bytes = prepared_open_index_estimated_bytes(&open);
    // Parsed Catalog structures are bounded using a deliberately conservative
    // four-times serialized-size estimate; dictionaries count owned string
    // capacities and container-node overhead directly. Compact query/Open
    // indexes count their owned vectors, hash buckets and collision storage;
    // Catalog Arcs do not double-count the already bounded Catalog objects.
    // The FTS temp database has its own explicit 16 MiB page-cache bound.
    let metadata_estimated_bytes = foundation_metadata_bytes(
        &discovery,
        &source_generation,
        &fts_signature,
        &discovered_targets,
        &unavailable_targets,
        &fts_failed_targets,
    )?;
    let foundation_resident_estimated_bytes = catalog_estimated_bytes
        .checked_add(fts.prefix_bytes())
        .and_then(|bytes| bytes.checked_add(metadata_estimated_bytes))
        .and_then(|bytes| bytes.checked_add(dictionary_estimated_bytes))
        .and_then(|bytes| bytes.checked_add(query_index_estimated_bytes))
        .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
    let resident_estimated_bytes = foundation_resident_estimated_bytes
        .checked_add(open_index_estimated_bytes)
        .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
    ensure_prepared_resident_budget(resident_estimated_bytes)?;
    let final_scan = recover_fts(
        storage
            .verify_course_fts(
                isolate,
                check_fts_scan(cancellation, "prepared_fts_verification_scan"),
            )
            .map_err(Into::into),
        isolate,
        cancellation,
    )?;
    if final_scan != initial_scan {
        return Err(PreparedServingError::PublicationChanged);
    }
    if storage.published_discovery_snapshot()? != published_discovery {
        return Err(PreparedServingError::PublicationChanged);
    }
    for (target, expected) in &target_generations {
        check_prepared_rebuild_cancellation(cancellation)?;
        if foundation_generation(storage, target)? != *expected {
            return Err(PreparedServingError::PublicationChanged);
        }
        if let Some(overlay) = open.get(target)
            && !overlay.matches_batch(storage.open_batch_state(target)?.as_ref())
        {
            return Err(PreparedServingError::PublicationChanged);
        }
    }
    for target in allowed_targets
        .iter()
        .filter(|key| !target_generations.contains_key(*key))
    {
        match foundation_generation(storage, target) {
            Err(error) if is_target_data_error(&error) => (),
            Err(error) => return Err(error),
            Ok(_) => return Err(PreparedServingError::PublicationChanged),
        }
    }
    let resident_high_watermark = PREPARED_RESIDENT_HIGH_WATERMARK
        .fetch_max(resident_estimated_bytes, Ordering::Relaxed)
        .max(resident_estimated_bytes);
    let build_elapsed = build_started.elapsed();
    tracing::info!(
        target: "bcsp_prepared_serving",
        phase = "prepared_snapshot_build",
        elapsed_us = u64::try_from(build_elapsed.as_micros()).unwrap_or(u64::MAX),
        elapsed_ms = build_elapsed.as_secs_f64() * 1_000.0,
        ready_targets = catalogs.len(),
        catalog_json_bytes,
        dictionary_estimated_bytes,
        query_index_estimated_bytes,
        open_index_estimated_bytes,
        foundation_resident_estimated_bytes,
        resident_estimated_bytes,
        resident_budget_bytes = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET,
        resident_high_watermark,
        fts_healthy = fts.healthy(),
        unavailable_targets = unavailable_targets.len(),
        fts_rows = fts_signature.corpus.row_count,
        fts_document_bytes = fts_signature.corpus.document_bytes,
        fts_index_bytes = fts.index_bytes,
        sqlite_cache_kib = PREPARED_SQLITE_CACHE_BYTE_BUDGET / 1024,
        aggregate_resident_budget_bytes = PREPARED_AGGREGATE_RESIDENT_BYTE_BUDGET,
        registry_capacity = 1_u8,
    );

    Ok(PreparedServingSnapshot {
        foundation: Arc::new(PreparedCatalogFoundation {
            discovery,
            discovered_targets,
            catalogs,
            query_corpora,
            source_generation,
            resident_estimated_bytes: foundation_resident_estimated_bytes,
            fts_signature,
            fts_failed_targets,
            unavailable_targets,
            fts,
        }),
        open,
        resident_estimated_bytes,
    })
}

fn target_storage_error(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::Json(_)
            | StorageError::Identity(_)
            | StorageError::InvalidStoredProjection { .. }
            | StorageError::InvalidStoredTraceId { .. }
            | StorageError::InvalidStoredTimestamp { .. }
            | StorageError::OrphanedStoredEntity { .. }
            | StorageError::InvalidStoredSourceOwnership { .. }
            | StorageError::InconsistentPublishedVersion { .. }
            | StorageError::MissingPublishedObservation { .. }
            | StorageError::UnknownRefreshStatus
            | StorageError::StoredIntegerOutOfRange
            | StorageError::Sqlite(
                rusqlite::Error::FromSqlConversionFailure(..)
                    | rusqlite::Error::IntegralValueOutOfRange(..)
                    | rusqlite::Error::Utf8Error(..)
                    | rusqlite::Error::InvalidColumnType(..)
            )
    )
}

fn is_target_data_error(error: &PreparedServingError) -> bool {
    match error {
        PreparedServingError::Projection(_)
        | PreparedServingError::TargetNotPrepared(_)
        | PreparedServingError::Query(
            QueryError::ForeignOpenEvidence | QueryError::DuplicateOpenEvidence,
        ) => true,
        PreparedServingError::Corpus(error) => *error != CorpusError::Cancelled,
        PreparedServingError::Storage(error) => target_storage_error(error),
        PreparedServingError::Runtime(SharedRuntimeError::OpenProjection { source, .. }) => {
            match source {
                OpenProjectionError::Storage(error) => target_storage_error(error),
                OpenProjectionError::TargetNotPublished
                | OpenProjectionError::SectionNotPublished
                | OpenProjectionError::MissingRelatedRow { .. }
                | OpenProjectionError::InvalidTimestamp { .. }
                | OpenProjectionError::InvalidValue { .. }
                | OpenProjectionError::InconsistentState { .. }
                | OpenProjectionError::UnknownFailureCode
                | OpenProjectionError::Freshness(
                    OpenFreshnessError::ZeroInterval | OpenFreshnessError::TimestampOverflow,
                ) => true,
                OpenProjectionError::RutgersDay => false,
            }
        }
        _ => false,
    }
}

fn target_result<T>(
    result: Result<T, PreparedServingError>,
    target: &TermCampusKey,
    isolate: bool,
    unavailable: &mut BTreeSet<TermCampusKey>,
) -> Result<Option<T>, PreparedServingError> {
    match result {
        Err(error) if isolate && is_target_data_error(&error) => {
            tracing::warn!(target: "bcsp_prepared_serving", ?target, ?error, "Catalog target excluded until a successful rebuild");
            unavailable.insert(target.clone());
            Ok(None)
        }
        other => other.map(Some),
    }
}

fn serialized_bytes<T: serde::Serialize>(value: &T) -> Result<u64, PreparedServingError> {
    let mut writer = CountingWriter::default();
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.bytes)
}

fn merge_reused_discovery(
    discovery: &mut CatalogDiscoveryResponseV1,
    previous: &CatalogDiscoveryResponseV1,
    reuse_discovery: &BTreeSet<TermCampusKey>,
    catalogs: &BTreeMap<TermCampusKey, PreparedTargetCatalog>,
) {
    let mut subjects: BTreeMap<_, _> = std::mem::take(&mut discovery.subjects)
        .into_iter()
        .map(|s| ((s.target.clone(), s.code.clone()), s))
        .collect();
    for subject in &previous.subjects {
        if reuse_discovery.contains(&subject.target)
            && matches!(
                subject.provenance,
                CatalogSubjectProvenanceV1::Catalog { .. }
            )
        {
            subjects
                .entry((subject.target.clone(), subject.code.clone()))
                .or_insert_with(|| {
                    let mut subject = subject.clone();
                    if let CatalogSubjectProvenanceV1::Catalog { catalog, .. } =
                        &mut subject.provenance
                    {
                        catalog.clone_from(&catalogs[&subject.target].catalog.provenance);
                    }
                    subject
                });
        }
    }
    discovery.subjects = subjects.into_values().collect();
    discovery.core_code_dictionaries.extend(
        previous
            .core_code_dictionaries
            .iter()
            .filter(|d| reuse_discovery.contains(&d.target))
            .map(|d| {
                let mut d = d.clone();
                d.provenance
                    .clone_from(&catalogs[&d.target].catalog.provenance);
                d
            }),
    );
    discovery
        .core_code_dictionaries
        .sort_by(|a, b| a.target.cmp(&b.target));
}

fn load_prepared_catalog(
    storage: &mut OperationalStorage,
    target: &TermCampusKey,
) -> Result<PublishedCatalogSnapshot, PreparedServingError> {
    let started = Instant::now();
    let catalog = storage.published_catalog_snapshot(target)?;
    tracing::debug!(target: "bcsp_performance", phase = "sqlite_discovery_catalog_load",
        elapsed_us = elapsed_micros_u64(started), target_key = ?target);
    catalog.ok_or_else(|| PreparedServingError::TargetNotPrepared(target.clone()))
}

fn scan_fts(
    storage: &OperationalStorage,
    target: Option<&TermCampusKey>,
    cancellation: Option<&PreparedRebuildCancellation>,
    final_scan: bool,
    mut visit: impl FnMut(PublishedCourseFtsDocument) -> bcsp_operational_storage::StorageResult<()>,
) -> Result<CourseFtsSignatures, PreparedServingError> {
    check_prepared_rebuild_cancellation(cancellation)?;
    let mut first = true;
    let result = storage.visit_course_fts_with_signatures(target, |document| {
        if first {
            let phase = if final_scan {
                "prepared_fts_verification_scan"
            } else {
                "prepared_fts_initial_scan"
            };
            tracing::debug!(target: "bcsp_performance", phase);
        }
        first = false;
        if cancellation.is_some_and(PreparedRebuildCancellation::requested) {
            return Err(StorageError::InjectedFault(
                "prepared serving rebuild cancelled",
            ));
        }
        visit(document)
    });
    check_prepared_rebuild_cancellation(cancellation)?;
    Ok(result?)
}

fn build_prepared_query_corpora(
    catalogs: &BTreeMap<TermCampusKey, PreparedTargetCatalog>,
    base: Option<&PreparedCatalogFoundation>,
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<BTreeMap<String, Arc<PreparedCatalogCorpus>>, PreparedServingError> {
    let mut by_term = BTreeMap::<String, Vec<Arc<NormalizedCatalogV1>>>::new();
    for entry in catalogs.values() {
        let catalog = &entry.catalog;
        by_term
            .entry(catalog.target.term().as_str().to_owned())
            .or_default()
            .push(Arc::clone(catalog));
    }
    let mut corpora = BTreeMap::new();
    for (term, catalogs) in by_term {
        check_prepared_rebuild_cancellation(cancellation)?;
        if let Some(base) = base
            && let Some(corpus) = base.query_corpora.get(&term)
            && corpus.target_versions().len() == catalogs.len()
            && catalogs.iter().all(|catalog| {
                base.catalogs
                    .get(&catalog.target)
                    .is_some_and(|old| Arc::ptr_eq(&old.catalog, catalog))
            })
        {
            corpora.insert(term, corpus.clone());
            continue;
        }
        let corpus = PreparedCatalogCorpus::try_new_with_cancellation(catalogs, || {
            cancellation.is_some_and(PreparedRebuildCancellation::requested)
        })
        .map_err(|error| match error {
            CorpusError::Cancelled => PreparedServingError::RebuildCancelled,
            error => PreparedServingError::Corpus(error),
        })?;
        corpora.insert(term, Arc::new(corpus));
    }
    Ok(corpora)
}

fn arc_header_bytes() -> u64 {
    (2 * std::mem::size_of::<usize>()) as u64
}

fn foundation_metadata_bytes(
    discovery: &CatalogDiscoveryResponseV1,
    source: &FoundationSourceGeneration,
    signatures: &CourseFtsSignatures,
    selected: &BTreeSet<TermCampusKey>,
    unavailable: &BTreeSet<TermCampusKey>,
    fts_failed_targets: &BTreeSet<TermCampusKey>,
) -> Result<u64, PreparedServingError> {
    // Use the same conservative serialized-size multiplier as the normalized Catalogs.
    let mut bytes = serialized_bytes(discovery)?
        .saturating_mul(4)
        .saturating_add(std::mem::size_of::<PreparedCatalogFoundation>() as u64);
    fn spare_bytes<T>(values: &Vec<T>) -> u64 {
        ((values.capacity() - values.len()) * std::mem::size_of::<T>()) as u64
    }
    // Filtering the selector can leave capacity for entries outside the window.
    bytes = bytes
        .saturating_add(spare_bytes(&discovery.targets))
        .saturating_add(spare_bytes(&discovery.subjects))
        .saturating_add(spare_bytes(&discovery.sources))
        .saturating_add(spare_bytes(&discovery.core_code_dictionaries));
    for dict in &discovery.core_code_dictionaries {
        bytes = bytes.saturating_add(spare_bytes(&dict.options));
    }
    let strings = |value: &Option<String>| value.as_ref().map_or(0, |s| s.capacity() as u64);
    bytes = bytes.saturating_add(strings(&source.discovery.semantic_sha256));
    for obs in [
        &source.discovery.last_attempt,
        &source.discovery.last_success,
        &source.discovery.last_published,
        &source.discovery.last_nonempty,
    ]
    .into_iter()
    .flatten()
    {
        bytes = bytes
            .saturating_add(obs.started_at.capacity() as u64)
            .saturating_add(
                (obs.source_content_sha256.capacity() * std::mem::size_of::<String>()) as u64,
            );
        for value in [
            &obs.completed_at,
            &obs.semantic_sha256,
            &obs.error_stage,
            &obs.error_code,
            &obs.diagnostic_token,
        ] {
            bytes = bytes.saturating_add(strings(value));
        }
        for hash in &obs.source_content_sha256 {
            bytes = bytes.saturating_add(hash.capacity() as u64);
        }
    }
    let key_bytes = |key: &TermCampusKey| {
        (std::mem::size_of::<TermCampusKey>()
            + key.term().as_str().len()
            + key.campus().as_str().len()
            + 3 * std::mem::size_of::<usize>()) as u64
    };
    for (key, generation) in &source.targets {
        bytes = bytes
            .saturating_add(key_bytes(key))
            .saturating_add(std::mem::size_of_val(generation) as u64)
            .saturating_add(strings(&generation.accepted_semantic_sha256));
        if generation.ready {
            bytes = bytes
                .saturating_add(key_bytes(key))
                .saturating_add(std::mem::size_of::<PreparedTargetCatalog>() as u64)
                .saturating_add(2 * arc_header_bytes());
        }
    }
    for key in selected.iter().chain(unavailable).chain(fts_failed_targets) {
        bytes = bytes.saturating_add(key_bytes(key));
    }
    for (key, signature) in &signatures.by_target {
        bytes = bytes
            .saturating_add(key_bytes(key))
            .saturating_add(std::mem::size_of_val(signature) as u64)
            .saturating_add(signature.sha256.capacity() as u64);
    }
    Ok(bytes.saturating_add(signatures.corpus.sha256.capacity() as u64))
}

fn prepared_query_index_estimated_bytes(
    corpora: &BTreeMap<String, Arc<PreparedCatalogCorpus>>,
) -> u64 {
    let mut bytes = u64::try_from(std::mem::size_of_val(corpora)).unwrap_or(u64::MAX);
    for (term, corpus) in corpora {
        bytes = bytes
            .saturating_add(
                u64::try_from(
                    std::mem::size_of::<String>()
                        + std::mem::size_of::<Arc<PreparedCatalogCorpus>>()
                        + 3 * std::mem::size_of::<usize>(),
                )
                .unwrap_or(u64::MAX),
            )
            .saturating_add(u64::try_from(term.capacity()).unwrap_or(u64::MAX))
            .saturating_add(corpus.index_estimated_bytes())
            .saturating_add(u64::try_from(2 * std::mem::size_of::<usize>()).unwrap_or(u64::MAX));
    }
    bytes
}

fn prepared_open_target_estimated_bytes(
    target: &TermCampusKey,
    overlay: &PreparedOpenOverlay,
) -> u64 {
    u64::try_from(
        std::mem::size_of::<TermCampusKey>()
            + std::mem::size_of::<PreparedOpenOverlay>()
            + 3 * std::mem::size_of::<usize>(),
    )
    .unwrap_or(u64::MAX)
    .saturating_add(u64::try_from(target.term().as_str().len()).unwrap_or(u64::MAX))
    .saturating_add(u64::try_from(target.campus().as_str().len()).unwrap_or(u64::MAX))
    .saturating_add(overlay.execution_bytes)
    .saturating_add(u64::try_from(2 * std::mem::size_of::<usize>()).unwrap_or(u64::MAX))
}

fn prepared_open_index_estimated_bytes(open: &BTreeMap<TermCampusKey, PreparedOpenOverlay>) -> u64 {
    open.iter().fold(
        u64::try_from(std::mem::size_of_val(open)).unwrap_or(u64::MAX),
        |bytes, (target, overlay)| {
            bytes.saturating_add(prepared_open_target_estimated_bytes(target, overlay))
        },
    )
}

fn ensure_prepared_resident_budget(estimated_bytes: u64) -> Result<(), PreparedServingError> {
    if estimated_bytes > PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET {
        Err(PreparedServingError::ResidentBudgetExceeded {
            estimated_bytes,
            budget_bytes: PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET,
        })
    } else {
        Ok(())
    }
}

fn foundation_generation(
    storage: &OperationalStorage,
    target: &TermCampusKey,
) -> Result<FoundationTargetGeneration, PreparedServingError> {
    let mut catalog = storage.target_state(target)?;
    let complete = storage.complete_target_snapshot_state(target)?;
    if catalog
        .as_ref()
        .map_or(0, |state| state.current_content_version)
        != complete.catalog_content_version
    {
        return Err(PreparedServingError::PublicationChanged);
    }
    Ok(FoundationTargetGeneration {
        publication: catalog
            .as_mut()
            .and_then(|state| state.last_published.take()),
        catalog: FoundationCatalogGeneration {
            catalog_content_version: complete.catalog_content_version,
            derivation_version: catalog
                .as_ref()
                .map(|_| storage.catalog_derivation_version(target))
                .transpose()?,
            section_count: catalog.as_ref().map_or(0, |state| state.counts.sections),
            last_published: catalog
                .as_ref()
                .and_then(|state| state.last_published_observation_id),
            accepted_semantic_sha256: catalog.and_then(|state| state.accepted_semantic_sha256),
            ready: complete.ready,
        },
        open_catalog_content_version: complete.open_catalog_content_version,
        open_lkg_attempt: complete.open_lkg_attempt_id,
    })
}

/// Reprojects only the lightweight Open overlay while sharing the immutable
/// Catalog/FTS foundation. A 30-second Open refresh must never rebuild the
/// complete Catalog corpus.
pub fn rebuild_prepared_open_overlay<C, P>(
    storage: &mut OperationalStorage,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    base: &Arc<PreparedServingSnapshot>,
    targets: &[TermCampusKey],
) -> Result<PreparedServingSnapshot, PreparedServingError>
where
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    let policy = runtime.refresh_policy()?;
    let targets = targets.iter().collect::<BTreeSet<_>>();
    let mut open = base.open.clone();
    for target in targets {
        if base.foundation.source_generation.targets.get(target)
            != Some(&foundation_generation(storage, target)?.catalog)
        {
            return Err(PreparedServingError::TargetNotPrepared(target.clone()));
        }
        let catalog = base
            .foundation
            .catalogs
            .get(target)
            .map(|entry| entry.catalog.as_ref())
            .ok_or_else(|| PreparedServingError::TargetNotPrepared((*target).clone()))?;
        let corpus = base.query_corpus(target)?;
        let overlay = project_prepared_open_overlay(
            storage,
            runtime,
            open_runtime,
            policy,
            target,
            catalog,
            corpus,
        )?;
        open.insert((*target).clone(), overlay);
    }
    let open_index_estimated_bytes = prepared_open_index_estimated_bytes(&open);
    let resident_estimated_bytes = base
        .foundation
        .resident_estimated_bytes
        .checked_add(open_index_estimated_bytes)
        .ok_or(PreparedServingError::StoredIntegerOutOfRange)?;
    let snapshot = PreparedServingSnapshot {
        foundation: Arc::clone(&base.foundation),
        open,
        resident_estimated_bytes,
    };
    let replacement_peak_estimated_bytes = snapshot.replacement_peak(Some(base));
    ensure_prepared_resident_budget(replacement_peak_estimated_bytes)?;
    PREPARED_RESIDENT_HIGH_WATERMARK.fetch_max(replacement_peak_estimated_bytes, Ordering::Relaxed);
    tracing::info!(target: "bcsp_prepared_serving", phase = "prepared_open_overlay_rebuild",
        open_index_estimated_bytes, resident_estimated_bytes, replacement_peak_estimated_bytes);
    Ok(snapshot)
}

// The version-bound Catalog already contains every Section identity. Only the
// Open evidence and counters need authoritative reads during this projection.
struct PreparedOpenReadStore<'a> {
    catalog: &'a NormalizedCatalogV1,
    storage: &'a OperationalStorage,
}

impl bcsp_open::OpenStatusReadStore for PreparedOpenReadStore<'_> {
    fn serving_open_catalog_snapshot(
        &mut self,
        target: &TermCampusKey,
    ) -> StorageResult<Option<OpenCatalogSnapshot>> {
        Ok(
            (&self.catalog.target == target).then(|| OpenCatalogSnapshot {
                target: target.clone(),
                content_version: self.catalog.content_version.get(),
                sections: self
                    .catalog
                    .sections
                    .iter()
                    .map(|section| section.key.clone())
                    .collect(),
            }),
        )
    }

    fn open_batch_state(&self, target: &TermCampusKey) -> StorageResult<Option<OpenBatchState>> {
        self.storage.open_batch_state(target)
    }

    fn open_attempt(
        &self,
        attempt: &bcsp_contracts::TraceId,
    ) -> StorageResult<Option<OpenAttemptRecord>> {
        self.storage.open_attempt(attempt)
    }

    fn open_batch_observation(
        &self,
        attempt: &bcsp_contracts::TraceId,
    ) -> StorageResult<Option<OpenBatchObservation>> {
        self.storage.open_batch_observation(attempt)
    }

    fn open_section_current(
        &self,
        target: &TermCampusKey,
    ) -> StorageResult<Vec<OpenSectionCurrent>> {
        self.storage.open_section_current(target)
    }

    fn open_day_counters(
        &self,
        target: &TermCampusKey,
        day: &str,
    ) -> StorageResult<OpenAttemptCounters> {
        self.storage.open_day_counters(target, day)
    }

    fn open_service_day_counters(&self, day: &str) -> StorageResult<OpenAttemptCounters> {
        self.storage.open_service_day_counters(day)
    }

    fn open_run_counters(
        &self,
        target: &TermCampusKey,
        run: &bcsp_contracts::TraceId,
    ) -> StorageResult<OpenAttemptCounters> {
        self.storage.open_run_counters(target, run)
    }
}

fn project_prepared_open_overlay<C, P>(
    storage: &mut OperationalStorage,
    runtime: &SharedRuntimeContext<C, P>,
    open_runtime: &OpenRuntimeSnapshotRegistry,
    policy: RefreshPolicy,
    target: &TermCampusKey,
    catalog: &NormalizedCatalogV1,
    corpus: &PreparedCatalogCorpus,
) -> Result<PreparedOpenOverlay, PreparedServingError>
where
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    let before = (
        storage.complete_target_snapshot_state(target)?,
        storage.open_batch_state(target)?,
    );
    if !before.0.ready || before.0.catalog_content_version != catalog.content_version.get() {
        return Err(PreparedServingError::PublicationChanged);
    }
    let scheduler = open_runtime.snapshot(target)?;
    // Bind the policy already acquired for this build and read the request clock once.
    let context = SharedRuntimeContext::new(
        runtime.counter_audience(),
        || runtime.now(),
        crate::FixedRefreshPolicyProvider::new(policy),
    );
    let projection = context.projection_runtime(&scheduler)?;
    let started = Instant::now();
    let projected = bcsp_open::project_open_status(
        &mut PreparedOpenReadStore { catalog, storage },
        target,
        &projection,
    );
    tracing::debug!(target: "bcsp_performance", phase = "open_status_projection",
        elapsed_us = elapsed_micros_u64(started), target_key = ?target);
    let projected = projected.map_err(|source| SharedRuntimeError::OpenProjection {
        target: target.clone(),
        source,
    })?;
    let after = (
        storage.complete_target_snapshot_state(target)?,
        storage.open_batch_state(target)?,
    );
    if after != before {
        if !after.0.ready || after.0.catalog_content_version != catalog.content_version.get() {
            return Err(PreparedServingError::PublicationChanged);
        }
        return conservative_open_overlay(catalog, corpus, after.1.as_ref());
    }
    let evidence = projected
        .sections
        .into_iter()
        .map(crate::runtime_core::open_evidence)
        .collect::<Vec<_>>();
    prepared_open_overlay(catalog, corpus, after.1.as_ref(), evidence)
}

fn conservative_open_overlay(
    catalog: &NormalizedCatalogV1,
    corpus: &PreparedCatalogCorpus,
    state: Option<&bcsp_operational_storage::OpenBatchState>,
) -> Result<PreparedOpenOverlay, PreparedServingError> {
    prepared_open_overlay(
        catalog,
        corpus,
        state,
        catalog
            .sections
            .iter()
            .map(|section| OpenEvidence {
                section_key: section.key.clone(),
                evidence: LiveOpenEvidenceV1 {
                    state: LiveOpenStateV1::Unknown,
                    observed_at: None,
                    fresh_until: None,
                    uncertainty: Some(MatchReasonCode::SourceUnavailable),
                },
            })
            .collect(),
    )
}

fn prepared_open_overlay(
    catalog: &NormalizedCatalogV1,
    corpus: &PreparedCatalogCorpus,
    batch: Option<&bcsp_operational_storage::OpenBatchState>,
    evidence: Vec<OpenEvidence>,
) -> Result<PreparedOpenOverlay, PreparedServingError> {
    let execution = PreparedQueryOpenOverlay::try_new(corpus, &catalog.target, evidence)?;
    Ok(PreparedOpenOverlay {
        catalog_content_version: catalog.content_version,
        observation_sequence: batch.map_or(0, |s| s.last_observation_sequence),
        attempt_sequence: batch.map_or(0, |s| s.last_attempt_sequence),
        last_failure_attempt_sequence: batch.and_then(|s| s.last_failure_attempt_sequence),
        execution_bytes: execution.index_estimated_bytes(),
        execution: Some(Arc::new(execution)),
    })
}

struct PreparedFtsIndex {
    connection: Option<Mutex<Connection>>,
    // Source-order checkpoints allow an unchanged index to be shared without
    // buffering the corpus or rebuilding a temporary FTS database.
    prefixes: Option<Vec<[u8; 32]>>,
    index_bytes: u64,
}

impl PreparedFtsIndex {
    fn healthy(&self) -> bool {
        self.connection.is_some()
    }

    fn unavailable() -> Self {
        Self {
            connection: None,
            prefixes: None,
            index_bytes: 0,
        }
    }

    fn reader(&self) -> Result<std::sync::MutexGuard<'_, Connection>, PreparedServingError> {
        self.connection
            .as_ref()
            .ok_or(PreparedServingError::PreparedFtsUnavailable)?
            .lock()
            .map_err(|_| PreparedServingError::PreparedFtsUnavailable)
    }

    fn prefix_bytes(&self) -> u64 {
        self.prefixes
            .as_ref()
            .map_or(0, |prefixes| prefixes.capacity() as u64 * 32)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn build(documents: &[PublishedCourseFtsDocument]) -> Result<Self, PreparedServingError> {
        let mut connection = prepared_fts_connection()?;
        let transaction = connection.transaction()?;
        {
            let mut insert = transaction.prepare(
                "INSERT INTO prepared_course_fts
                    (target_id, course_string, fingerprint, content_version, document)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for document in documents {
                insert.execute(params![
                    target_id(&document.key.group().target()),
                    document.key.group().course_string().as_str(),
                    document.key.fingerprint().as_str(),
                    i64::try_from(document.content_version)
                        .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?,
                    &document.document,
                ])?;
            }
        }
        transaction.commit()?;
        let index_bytes = prepared_fts_index_bytes(&connection)?;
        Ok(Self {
            connection: Some(Mutex::new(connection)),
            prefixes: None,
            index_bytes,
        })
    }

    fn search(
        &self,
        target: &TermCampusKey,
        content_version: u64,
        tokens: &CourseTextSearchTokens,
    ) -> Result<Vec<CourseVariantSearchHit>, PreparedServingError> {
        if content_version == 0 {
            return Err(PreparedServingError::InvalidFtsInput {
                field: "content_version",
            });
        }
        let connection = self.reader()?;
        let query = fts5_literal_and_query(tokens);
        let mut statement = connection.prepare_cached(
            "SELECT course_string, fingerprint
               FROM prepared_course_fts
              WHERE prepared_course_fts MATCH ?1
                AND target_id = ?2
                AND content_version = ?3
              ORDER BY bm25(prepared_course_fts),
                       course_string COLLATE BINARY,
                       fingerprint COLLATE BINARY",
        )?;
        let rows = statement.query_map(
            params![
                query,
                target_id(target),
                i64::try_from(content_version)
                    .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        rows.enumerate()
            .map(|(rank, row)| {
                let (course_string, fingerprint) = row?;
                let group = bcsp_contracts::CourseGroupKey::try_new(
                    target.term().as_str(),
                    target.campus().as_str(),
                    &course_string,
                )?;
                Ok(CourseVariantSearchHit {
                    key: bcsp_contracts::CourseVariantKey::try_new(group, &fingerprint)?,
                    fts_rank: u32::try_from(rank)
                        .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?,
                })
            })
            .collect()
    }

    fn terms(
        &self,
        target: &TermCampusKey,
        content_version: u64,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>, PreparedServingError> {
        if content_version == 0 || limit == 0 {
            return Err(PreparedServingError::InvalidFtsInput {
                field: "filter_options",
            });
        }
        let connection = self.reader()?;
        let query = query.unwrap_or("");
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut statement = connection.prepare_cached(
            "SELECT DISTINCT vocab.term
               FROM prepared_course_fts_vocab AS vocab
               JOIN prepared_course_fts AS f ON f.rowid = vocab.doc
              WHERE f.target_id = ?1
                AND f.content_version = ?2
                AND (?3 = '' OR instr(lower(vocab.term), lower(?3)) > 0)
              ORDER BY vocab.term COLLATE NOCASE, vocab.term COLLATE BINARY
              LIMIT ?4",
        )?;
        let rows = statement.query_map(
            params![
                target_id(target),
                i64::try_from(content_version)
                    .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?,
                query,
                limit
            ],
            |row| row.get::<_, String>(0),
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(PreparedServingError::Sqlite)
    }

    /// Streams the complete target/version vocabulary directly into its final
    /// ordered set. The foundation build must not allocate an unbounded
    /// intermediate `Vec` before the resident-budget gate can account for the
    /// owned dictionary strings.
    fn term_set(
        &self,
        target: &TermCampusKey,
        content_version: u64,
    ) -> Result<BTreeSet<String>, PreparedServingError> {
        if content_version == 0 {
            return Err(PreparedServingError::InvalidFtsInput {
                field: "filter_options",
            });
        }
        let connection = self.reader()?;
        let mut statement = connection.prepare_cached(
            "SELECT DISTINCT vocab.term
               FROM prepared_course_fts_vocab AS vocab
               JOIN prepared_course_fts AS f ON f.rowid = vocab.doc
              WHERE f.target_id = ?1
                AND f.content_version = ?2
              ORDER BY vocab.term COLLATE NOCASE, vocab.term COLLATE BINARY",
        )?;
        let rows = statement.query_map(
            params![
                target_id(target),
                i64::try_from(content_version)
                    .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?
            ],
            |row| row.get::<_, String>(0),
        )?;
        let mut values = BTreeSet::new();
        for row in rows {
            values.insert(row?);
        }
        Ok(values)
    }

    fn term_exists(
        &self,
        target: &TermCampusKey,
        content_version: u64,
        term: &str,
    ) -> Result<bool, PreparedServingError> {
        if content_version == 0 || term.is_empty() {
            return Err(PreparedServingError::InvalidFtsInput {
                field: "dynamic_filter_validation",
            });
        }
        let connection = self.reader()?;
        connection
            .prepare_cached(
                "SELECT 1
                   FROM prepared_course_fts_vocab AS vocab
                   JOIN prepared_course_fts AS f ON f.rowid = vocab.doc
                  WHERE f.target_id = ?1
                    AND f.content_version = ?2
                    AND lower(vocab.term) = lower(?3)
                  LIMIT 1",
            )?
            .query_row(
                params![
                    target_id(target),
                    i64::try_from(content_version)
                        .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?,
                    term
                ],
                |_| Ok(()),
            )
            .optional()
            .map(|found| found.is_some())
            .map_err(PreparedServingError::Sqlite)
    }
}

const INSERT_FTS: &str = "INSERT INTO prepared_course_fts
    (target_id, course_string, fingerprint, content_version, document) VALUES (?1,?2,?3,?4,?5)";

fn check_fts_scan<'a>(
    cancellation: Option<&'a PreparedRebuildCancellation>,
    phase: &'static str,
) -> impl FnMut() -> bcsp_operational_storage::StorageResult<()> + 'a {
    let mut first = true;
    move || {
        if std::mem::take(&mut first) {
            tracing::debug!(target: "bcsp_performance", phase);
        }
        if cancellation.is_some_and(PreparedRebuildCancellation::requested) {
            return Err(StorageError::InjectedFault(
                "prepared serving rebuild cancelled",
            ));
        }
        Ok(())
    }
}

// Only matching source prefixes are copied, from the previous sealed index.
// Release its read lock between batches so requests can continue to search it.
fn start_fts_replacement(
    base: Option<&PreparedFtsIndex>,
    prefix_rows: u64,
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<Connection, PreparedServingError> {
    let connection = prepared_fts_connection()?;
    connection.execute_batch("BEGIN")?;
    if let Some(base) = base {
        let mut insert = connection.prepare_cached(INSERT_FTS)?;
        let prefix_rows = i64::try_from(prefix_rows)
            .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?;
        let mut first = 1_i64;
        while first <= prefix_rows {
            check_prepared_rebuild_cancellation(cancellation)?;
            let last = prefix_rows.min(first + 127);
            let old = base.reader()?;
            let mut statement = old.prepare_cached("SELECT target_id, course_string, fingerprint, content_version, document FROM prepared_course_fts WHERE rowid BETWEEN ?1 AND ?2 ORDER BY rowid")?;
            let mut rows = statement.query(params![first, last])?;
            while let Some(row) = rows.next()? {
                insert.execute(params![
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?
                ])?;
            }
            first = last + 1;
        }
    }
    Ok(connection)
}

fn append_fts_documents(
    connection: &Connection,
    documents: &[PublishedCourseFtsDocument],
) -> Result<(), PreparedServingError> {
    let mut insert = connection.prepare_cached(INSERT_FTS)?;
    for document in documents {
        insert.execute(params![
            target_id(&document.key.group().target()),
            document.key.group().course_string().as_str(),
            document.key.fingerprint().as_str(),
            i64::try_from(document.content_version)
                .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?,
            &document.document
        ])?;
    }
    Ok(())
}

fn recover_fts<T>(
    result: Result<T, PreparedServingError>,
    isolate: bool,
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<Option<T>, PreparedServingError> {
    check_prepared_rebuild_cancellation(cancellation)?;
    match result {
        Err(error) if isolate => {
            tracing::warn!(target: "bcsp_prepared_serving", ?error, "full-text index unavailable until a successful rebuild");
            Ok(None)
        }
        other => other.map(Some),
    }
}

fn prepare_immutable_fts(
    storage: &OperationalStorage,
    base: Option<&Arc<PreparedFtsIndex>>,
    isolate: bool,
    cancellation: Option<&PreparedRebuildCancellation>,
) -> Result<(Arc<PreparedFtsIndex>, Option<CourseFtsScan>), PreparedServingError> {
    let base = base.filter(|index| index.prefixes.is_some());
    let checkpoints = base.and_then(|index| index.prefixes.as_deref());
    let mut prefixes = Vec::new();
    let mut matched_rows = 0_u64;
    let mut candidate = Ok(None);
    let scan = storage.visit_prepared_fts_chunks(
        isolate,
        check_fts_scan(cancellation, "prepared_fts_initial_scan"),
        |docs, digest| {
            let matches = checkpoints.and_then(|old| old.get(prefixes.len())) == Some(&digest);
            prefixes.push(digest);
            if matches!(candidate, Ok(None)) && matches {
                matched_rows += docs.len() as u64;
            } else if let Ok(current) = &mut candidate {
                let write = (|| {
                    if current.is_none() {
                        *current = Some(start_fts_replacement(
                            base.map(Arc::as_ref),
                            matched_rows,
                            cancellation,
                        )?);
                    }
                    append_fts_documents(current.as_ref().expect("initialized index"), docs)
                })();
                if let Err(error) = write {
                    candidate = Err(error);
                }
            }
            Ok(())
        },
    );
    let Some(report) = recover_fts(scan.map_err(Into::into), isolate, cancellation)? else {
        return Ok((Arc::new(PreparedFtsIndex::unavailable()), None));
    };
    if report.has_unassigned_rows {
        return Ok((Arc::new(PreparedFtsIndex::unavailable()), Some(report)));
    }
    let finish = || -> Result<Arc<PreparedFtsIndex>, PreparedServingError> {
        let connection = match candidate? {
            None if report.failed_targets.is_empty()
                && checkpoints == Some(prefixes.as_slice()) =>
            {
                return Ok(Arc::clone(base.expect("matching source checkpoints")));
            }
            None => start_fts_replacement(base.map(Arc::as_ref), matched_rows, cancellation)?,
            Some(connection) => connection,
        };
        for key in &report.failed_targets {
            connection.execute(
                "DELETE FROM prepared_course_fts WHERE target_id = ?1",
                [target_id(key)],
            )?;
        }
        connection.execute_batch("COMMIT")?;
        Ok(Arc::new(PreparedFtsIndex {
            index_bytes: prepared_fts_index_bytes(&connection)?,
            connection: Some(Mutex::new(connection)),
            prefixes: report.failed_targets.is_empty().then_some(prefixes),
        }))
    };
    let index = recover_fts(finish(), isolate, cancellation)?
        .unwrap_or_else(|| Arc::new(PreparedFtsIndex::unavailable()));
    Ok((index, Some(report)))
}

fn prepared_fts_connection() -> Result<Connection, PreparedServingError> {
    // An empty SQLite filename creates a process-owned temporary file that is
    // removed on close. The explicit negative cache_size is a 16 MiB page-cache
    // ceiling; mmap is disabled so historical corpus growth consumes disk, not
    // unbounded process memory.
    let connection = Connection::open("")?;
    connection.execute_batch(
        "PRAGMA cache_size = -16384;
         PRAGMA mmap_size = 0;
         PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         CREATE VIRTUAL TABLE prepared_course_fts USING fts5(
             target_id UNINDEXED,
             course_string UNINDEXED,
             fingerprint UNINDEXED,
             content_version UNINDEXED,
             document,
             tokenize = 'unicode61 remove_diacritics 2'
         );
         CREATE VIRTUAL TABLE prepared_course_fts_vocab
         USING fts5vocab(prepared_course_fts, instance);",
    )?;
    Ok(connection)
}

fn prepared_fts_index_bytes(connection: &Connection) -> Result<u64, PreparedServingError> {
    let page_count = connection.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))?;
    let page_size = connection.query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))?;
    let page_count =
        u64::try_from(page_count).map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?;
    let page_size =
        u64::try_from(page_size).map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?;
    page_count
        .checked_mul(page_size)
        .ok_or(PreparedServingError::StoredIntegerOutOfRange)
}

#[derive(Default)]
struct CountingWriter {
    bytes: u64,
}

impl Write for CountingWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.bytes = self
            .bytes
            .checked_add(u64::try_from(buffer.len()).unwrap_or(u64::MAX))
            .ok_or_else(|| io::Error::other("prepared Catalog byte count overflow"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn target_id(target: &TermCampusKey) -> String {
    format!("{}/{}", target.term(), target.campus())
}

fn fts5_literal_and_query(tokens: &CourseTextSearchTokens) -> String {
    tokens
        .as_slice()
        .iter()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

#[derive(Debug, Error)]
pub enum PreparedServingError {
    #[error("prepared serving snapshot is unavailable")]
    SnapshotUnavailable,
    #[error("prepared serving snapshot is rebuilding after publication")]
    SnapshotRebuilding,
    #[error("prepared serving registry is unavailable")]
    RegistryUnavailable,
    #[error("another prepared publication barrier is already active")]
    PublicationBarrierBusy,
    #[error("prepared publication barrier ticket is unavailable")]
    PublicationBarrierUnavailable,
    #[error("prepared publication worker is not accepting new publications")]
    PublicationWorkerUnavailable,
    #[error("prepared serving storage access is unavailable")]
    StorageAccessUnavailable,
    #[error("prepared serving build was superseded by a newer generation")]
    SupersededBuild,
    #[error("prepared serving rebuild was cancelled during shutdown")]
    RebuildCancelled,
    #[error("prepared FTS index is unavailable")]
    PreparedFtsUnavailable,
    #[error("prepared FTS input is invalid for {field}")]
    InvalidFtsInput { field: &'static str },
    #[error("prepared target is unavailable: {0:?}")]
    TargetNotPrepared(TermCampusKey),
    #[error("publication changed while a prepared snapshot was built")]
    PublicationChanged,
    #[error("prepared integer is outside the supported range")]
    StoredIntegerOutOfRange,
    #[error(
        "prepared foundation resident estimate {estimated_bytes} exceeds budget {budget_bytes}"
    )]
    ResidentBudgetExceeded {
        estimated_bytes: u64,
        budget_bytes: u64,
    },
    #[error("prepared target dictionary is unavailable")]
    PreparedDictionaryUnavailable,
    #[error("prepared SQLite operation failed")]
    Sqlite(#[from] rusqlite::Error),
    #[error("prepared storage read failed")]
    Storage(#[from] StorageError),
    #[error("prepared Catalog projection failed")]
    Projection(#[from] ProjectionError),
    #[error("prepared Catalog metric serialization failed")]
    Serialization(#[from] serde_json::Error),
    #[error("prepared runtime projection failed")]
    Runtime(#[from] SharedRuntimeError),
    #[error("prepared Open runtime registry failed")]
    OpenRuntime(#[from] OpenRuntimeSnapshotRegistryError),
    #[error("prepared term window failed")]
    TermWindow(#[from] RutgersTermWindowError),
    #[error("prepared text plan failed")]
    TextPlan(#[from] TextHitPlanError),
    #[error("prepared Catalog corpus failed")]
    Corpus(#[from] CorpusError),
    #[error("prepared query execution state failed")]
    Query(#[from] QueryError),
    #[error("prepared identity failed")]
    Identity(#[from] bcsp_contracts::IdentityError),
}

#[cfg(test)]
mod tests {
    use std::time::Duration as StdDuration;

    use super::*;
    use bcsp_catalog::{normalize_target, to_catalog_refresh_command};
    use bcsp_contracts::{
        CATALOG_CONTRACT_VERSION, CatalogDiscoveryAvailability, CatalogDiscoveryStatusV1,
        CourseGroupKey, CourseQueryRequestV1, CourseSortV1, CourseVariantKey, FilterRequestV1,
        FilterValuesInputV1, LiveOpenStateV1, MatchReasonCode, NormalizedFilterValuesV1,
        PageRequestV1, SectionKey, TermId, TraceId,
    };
    use bcsp_open::{GeneralOpenInterval, OpenCounterAudience};
    use bcsp_operational_storage::{
        BeginOpenPullAttemptCommand, EmptySnapshotDecision, FinishOpenPullSuccessCommand,
        OpenCacheStatus, OpenHttpAuditMetadata, OpenRequestLane, PublishOutcome,
    };
    use bcsp_rutgers_client::{SourceProvenance, decode_catalog_payload};
    use serde_json::json;
    use time::{Duration, OffsetDateTime};

    fn target(campus: &str) -> TermCampusKey {
        TermCampusKey::try_new("92026", campus).expect("target")
    }

    fn document(
        target: &TermCampusKey,
        course: &str,
        fingerprint: char,
        text: impl Into<String>,
    ) -> PublishedCourseFtsDocument {
        let group =
            CourseGroupKey::try_new(target.term().as_str(), target.campus().as_str(), course)
                .expect("group");
        PublishedCourseFtsDocument {
            key: CourseVariantKey::try_new(
                group,
                &format!("v1:{}", fingerprint.to_string().repeat(64)),
            )
            .expect("variant"),
            content_version: 1,
            document: text.into(),
        }
    }

    fn evidence(target: &TermCampusKey, uncertainty: Option<MatchReasonCode>) -> OpenEvidence {
        let now = OffsetDateTime::from_unix_timestamp(1_784_236_800).expect("fixed time");
        OpenEvidence {
            section_key: SectionKey::try_new(
                target.term().as_str(),
                target.campus().as_str(),
                "10001",
            )
            .expect("section"),
            evidence: LiveOpenEvidenceV1 {
                state: LiveOpenStateV1::Open,
                observed_at: Some(now),
                fresh_until: Some(now + Duration::minutes(5)),
                uncertainty,
            },
        }
    }

    fn dummy_snapshot(
        target: &TermCampusKey,
        observation_sequence: u64,
        attempt_sequence: u64,
        _uncertainty: Option<MatchReasonCode>,
    ) -> PreparedServingSnapshot {
        let now = OffsetDateTime::from_unix_timestamp(1_784_236_800).expect("fixed time");
        let fts = PreparedFtsIndex::build(&[]).expect("empty FTS");
        static EMPTY: std::sync::LazyLock<(DiscoveryState, CourseFtsSignatures)> =
            std::sync::LazyLock::new(|| {
                let storage = OperationalStorage::open_in_memory().unwrap();
                (
                    storage.discovery_state().unwrap(),
                    storage
                        .visit_course_fts_with_signatures(None, |_| Ok(()))
                        .unwrap(),
                )
            });
        PreparedServingSnapshot {
            foundation: Arc::new(PreparedCatalogFoundation {
                discovery: CatalogDiscoveryResponseV1 {
                    contract_version: CATALOG_CONTRACT_VERSION,
                    observed_at: now,
                    status: CatalogDiscoveryStatusV1 {
                        availability: CatalogDiscoveryAvailability::UnavailableNoFirstSuccess,
                        latest_attempt: None,
                        last_success: None,
                        is_stale: false,
                        error: None,
                    },
                    sources: Vec::new(),
                    targets: Vec::new(),
                    subjects: Vec::new(),
                    core_code_dictionaries: Vec::new(),
                },
                discovered_targets: BTreeSet::new(),
                catalogs: BTreeMap::new(),
                query_corpora: BTreeMap::new(),
                source_generation: FoundationSourceGeneration {
                    scope: RutgersTermWindowScope::Local,
                    discovery: EMPTY.0.clone(),
                    targets: BTreeMap::new(),
                },
                resident_estimated_bytes: 0,
                fts_signature: EMPTY.1.clone(),
                fts_failed_targets: BTreeSet::new(),
                unavailable_targets: BTreeSet::new(),
                fts: Arc::new(fts),
            }),
            open: BTreeMap::from([(
                target.clone(),
                PreparedOpenOverlay {
                    catalog_content_version: CatalogContentVersion::try_from(1).expect("version"),
                    observation_sequence,
                    attempt_sequence,
                    last_failure_attempt_sequence: None,
                    execution_bytes: 0,
                    execution: None,
                },
            )]),
            resident_estimated_bytes: 0,
        }
    }

    fn dummy_snapshot_many(
        entries: &[(TermCampusKey, u64, u64, Option<MatchReasonCode>)],
    ) -> PreparedServingSnapshot {
        let (first, observation, attempt, uncertainty) =
            entries.first().expect("at least one target");
        let mut snapshot = dummy_snapshot(first, *observation, *attempt, *uncertainty);
        snapshot.open = entries
            .iter()
            .map(
                |(target, observation_sequence, attempt_sequence, _uncertainty)| {
                    (
                        target.clone(),
                        PreparedOpenOverlay {
                            catalog_content_version: CatalogContentVersion::try_from(1)
                                .expect("version"),
                            observation_sequence: *observation_sequence,
                            attempt_sequence: *attempt_sequence,
                            last_failure_attempt_sequence: None,
                            execution_bytes: 0,
                            execution: None,
                        },
                    )
                },
            )
            .collect();
        snapshot
    }

    fn published_registry(
        target: &TermCampusKey,
    ) -> (Arc<PreparedServingRegistry>, Arc<PreparedServingSnapshot>) {
        let registry = Arc::new(PreparedServingRegistry::default());
        let snapshot = registry
            .publish_if_unchanged(None, dummy_snapshot(target, 7, 8, None))
            .expect("publish fixture");
        (registry, snapshot)
    }

    fn trace(suffix: u8) -> TraceId {
        format!("00000000-0000-4000-8000-{suffix:012x}")
            .parse()
            .expect("synthetic trace ID")
    }

    fn publish_worker_catalog(
        storage: &mut OperationalStorage,
        target: &TermCampusKey,
        observation: u8,
        title: &str,
    ) {
        let body = serde_json::to_vec(&[json!({
            "campusCode": target.campus().as_str(),
            "courseString": "01:198:111",
            "subject": "198",
            "courseNumber": "111",
            "title": title,
            "level": "U",
            "preReqNotes": "",
            "sections": [{
                "campusCode": target.campus().as_str(),
                "index": "10001",
                "number": "01",
                "sectionCourseType": "O",
                "openStatus": true,
                "meetingTimes": [{"meetingModeCode": "92", "campusLocation": "O"}],
                "instructors": [{"name": "Pat Smith"}]
            }]
        })])
        .expect("worker Catalog body");
        let normalized = normalize_target(
            target.clone(),
            decode_catalog_payload(&body).expect("decode worker Catalog"),
            SourceProvenance::from_body("SYNTHETIC_PREPARED_WORKER", "2026-07-18T00:00:00Z", &body),
        )
        .expect("normalize worker Catalog");
        let outcome = storage
            .apply_catalog_refresh(
                to_catalog_refresh_command(
                    &normalized,
                    trace(observation),
                    "2026-07-18T00:00:00Z",
                    "2026-07-18T00:00:01Z",
                )
                .expect("map worker Catalog"),
                EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
                bcsp_catalog::CATALOG_DERIVATION_VERSION,
            )
            .expect("publish worker Catalog");
        assert!(matches!(outcome, PublishOutcome::AppliedChanged { .. }));
    }

    fn publish_worker_open(
        storage: &mut OperationalStorage,
        target: &TermCampusKey,
        suffix: u8,
        open: bool,
    ) {
        let version = storage
            .target_state(target)
            .unwrap()
            .unwrap()
            .current_content_version;
        storage
            .begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
                attempt_id: trace(suffix),
                run_id: trace(suffix.saturating_add(1)),
                target: target.clone(),
                captured_catalog_content_version: version,
                rutgers_day: "2026-07-18".to_owned(),
                started_at: "2026-07-18T00:00:02Z".to_owned(),
                lane: OpenRequestLane::ActiveWatch,
                requested_interval_seconds: Some(30),
                effective_interval_seconds: Some(10),
                schedule_lag_ms: Some(0),
            })
            .expect("begin worker Open attempt");
        let section =
            SectionKey::try_new(target.term().as_str(), target.campus().as_str(), "10001")
                .expect("worker Section");
        storage
            .finish_open_pull_success(FinishOpenPullSuccessCommand {
                gate_hold: false,
                gate_catalog_set_identity: None,
                attempt_id: trace(suffix),
                completed_at: "2026-07-18T00:00:03Z".to_owned(),
                open_sections: open.then_some(section).into_iter().collect(),
                source_value_count: u64::from(open),
                watched_sections: Vec::new(),
                http: OpenHttpAuditMetadata {
                    http_status: Some(200),
                    cache_status: Some(OpenCacheStatus::Miss),
                    decoded_bytes: Some(2),
                    decoded_body_sha256: Some(format!("{:064x}", suffix)),
                    content_type: Some("application/json".to_owned()),
                    etag: None,
                    cache_control: None,
                    date: None,
                    age_seconds: None,
                    last_modified: None,
                    retry_after: None,
                    retry_after_seconds: None,
                },
            })
            .expect("finish worker Open attempt");
    }

    #[test]
    fn incremental_catalog_rebuild_reuses_unaffected_catalogs_dictionaries_term_corpora_and_fts() {
        let summer_nb = TermCampusKey::try_new("72026", "NB").unwrap();
        let summer_nk = TermCampusKey::try_new("72026", "NK").unwrap();
        let fall_nb = TermCampusKey::try_new("92026", "NB").unwrap();
        let mut db = OperationalStorage::open_in_memory().unwrap();
        for (target, suffix) in [(&summer_nb, 10), (&summer_nk, 20), (&fall_nb, 30)] {
            publish_worker_catalog(&mut db, target, suffix, "Original vocabulary");
            publish_worker_open(&mut db, target, suffix + 1, true);
        }
        let storage = Arc::new(Mutex::new(db));
        let now = OffsetDateTime::from_unix_timestamp(1_784_289_602).unwrap();
        let policy =
            RefreshPolicy::try_new(StdDuration::from_secs(600), GeneralOpenInterval::public())
                .unwrap();
        let runtime = SharedRuntimeContext::new(
            OpenCounterAudience::Public,
            move || now,
            crate::FixedRefreshPolicyProvider::new(policy),
        );
        let registry = PreparedServingRegistry::default();
        let open = OpenRuntimeSnapshotRegistry::default();
        let rebuild = || {
            rebuild_prepared_serving_from_access(
                &storage,
                &runtime,
                &open,
                ServiceRuntimeV1::Public,
                &registry,
            )
            .unwrap()
        };
        let before = rebuild();
        {
            let mut db = storage.lock().unwrap();
            publish_worker_catalog(&mut db, &summer_nk, 40, "Replacement algebra vocabulary");
            publish_worker_open(&mut db, &summer_nk, 41, false);
        }
        let after = rebuild();
        for target in [&summer_nb, &summer_nk, &fall_nb] {
            let old = &before.foundation.catalogs[target];
            let new = &after.foundation.catalogs[target];
            let retained = target != &summer_nk;
            assert_eq!(
                Arc::ptr_eq(&old.catalog, &new.catalog),
                retained,
                "{target:?}"
            );
            assert_eq!(
                Arc::ptr_eq(&old.dictionary, &new.dictionary),
                retained,
                "{target:?}"
            );
            if retained {
                assert_eq!(old.catalog_json_bytes, new.catalog_json_bytes);
                assert_eq!(
                    old.dictionary_estimated_bytes,
                    new.dictionary_estimated_bytes
                );
            }
        }
        assert!(!Arc::ptr_eq(
            &before.foundation.query_corpora["72026"],
            &after.foundation.query_corpora["72026"]
        ));
        assert!(Arc::ptr_eq(
            &before.foundation.query_corpora["92026"],
            &after.foundation.query_corpora["92026"]
        ));
        assert!(!Arc::ptr_eq(&before.foundation.fts, &after.foundation.fts));
        assert_ne!(
            before.foundation.fts_signature,
            after.foundation.fts_signature
        );
        publish_worker_open(&mut storage.lock().unwrap(), &summer_nb, 51, false);
        let refreshed = rebuild();
        assert!(Arc::ptr_eq(
            &after.foundation.fts,
            &refreshed.foundation.fts
        ));
        assert_eq!(
            after.foundation.fts_signature,
            refreshed.foundation.fts_signature
        );
        for target in [&summer_nb, &summer_nk, &fall_nb] {
            let old = &after.foundation.catalogs[target];
            let new = &refreshed.foundation.catalogs[target];
            assert!(Arc::ptr_eq(&old.catalog, &new.catalog));
            assert!(Arc::ptr_eq(&old.dictionary, &new.dictionary));
            assert!(Arc::ptr_eq(
                &after.foundation.query_corpora[target.term().as_str()],
                &refreshed.foundation.query_corpora[target.term().as_str()]
            ));
        }
        // The initial Catalog is indexed before its first complete Open snapshot.
        let fall_cm = TermCampusKey::try_new("92026", "CM").unwrap();
        publish_worker_catalog(
            &mut storage.lock().unwrap(),
            &fall_cm,
            70,
            "Camden vocabulary",
        );
        let unready = rebuild();
        assert!(!unready.is_ready(&fall_cm));
        publish_worker_open(&mut storage.lock().unwrap(), &fall_cm, 71, true);
        let ready = rebuild();
        assert!(ready.is_ready(&fall_cm));
        assert!(Arc::ptr_eq(&unready.foundation.fts, &ready.foundation.fts));
        assert!(!Arc::ptr_eq(
            &unready.foundation.query_corpora["92026"],
            &ready.foundation.query_corpora["92026"]
        ));
        assert!(Arc::ptr_eq(
            &unready.foundation.query_corpora["72026"],
            &ready.foundation.query_corpora["72026"]
        ));
    }

    #[test]
    fn core_code_dictionary_and_lookup_meet_in_ascii_uppercase() {
        let target = target("NB");
        let mut storage = OperationalStorage::open_in_memory().expect("in-memory storage");
        let body = serde_json::to_vec(&[json!({
            "campusCode": target.campus().as_str(),
            "courseString": "01:198:111",
            "subject": "198",
            "courseNumber": "111",
            "title": "Mixed-case core code",
            "level": "U",
            "preReqNotes": "",
            "coreCodes": [{
                "coreCode": "AHo",
                "coreCodeDescription": "Arts and Humanities (o)"
            }],
            "sections": [{
                "campusCode": target.campus().as_str(),
                "index": "10001",
                "number": "01",
                "sectionCourseType": "O",
                "openStatus": true,
                "meetingTimes": [{"meetingModeCode": "92", "campusLocation": "O"}],
                "instructors": [{"name": "Pat Smith"}]
            }]
        })])
        .expect("core Catalog body");
        let normalized = normalize_target(
            target.clone(),
            decode_catalog_payload(&body).expect("decode core Catalog"),
            SourceProvenance::from_body("SYNTHETIC_CORE_CASE", "2026-07-18T00:00:00Z", &body),
        )
        .expect("normalize core Catalog");
        storage
            .apply_catalog_refresh(
                to_catalog_refresh_command(
                    &normalized,
                    trace(61),
                    "2026-07-18T00:00:00Z",
                    "2026-07-18T00:00:01Z",
                )
                .expect("map core Catalog"),
                EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
                bcsp_catalog::CATALOG_DERIVATION_VERSION,
            )
            .expect("publish core Catalog");
        let published = storage
            .published_catalog_snapshot(&target)
            .expect("read published Catalog")
            .expect("published Catalog");
        let catalog = to_normalized_catalog_v1(&published).expect("normalized Catalog");
        assert_eq!(
            crate::query_service::known_value(&catalog.course_variants[0].core_codes),
            Some(&vec!["AHo".to_owned()]),
            "the stored variant keeps the feed's spelling"
        );

        let fts = PreparedFtsIndex::build(&[]).expect("empty FTS");
        let dictionary = build_prepared_dictionary(
            &catalog,
            fts.term_set(&target, catalog.content_version.get())
                .unwrap(),
            None,
        )
        .expect("dictionary");
        let core = &dictionary.dynamic_values[&FilterFieldId::CourseCoreCode];
        assert_eq!(
            core.iter().cloned().collect::<Vec<_>>(),
            vec!["AHO".to_owned()],
            "the dictionary holds the canonical uppercase form"
        );
        for requested in ["AHO", "AHo", "aho"] {
            assert!(
                core.contains(&normalize_dynamic_value(
                    FilterFieldId::CourseCoreCode,
                    requested
                )),
                "{requested} must validate against the AHo dictionary"
            );
        }
        assert!(!core.contains(&normalize_dynamic_value(
            FilterFieldId::CourseCoreCode,
            "AHP"
        )));
    }

    #[test]
    fn request_now_materializes_fresh_until_at_the_exact_boundary() {
        let target = target("NB");
        let value = evidence(&target, None);
        let fresh_until = value.evidence.fresh_until.expect("fresh until");
        assert_eq!(
            materialize_open_evidence_at(value.clone(), fresh_until)
                .evidence
                .uncertainty,
            None
        );
        assert_eq!(
            materialize_open_evidence_at(value, fresh_until + Duration::nanoseconds(1))
                .evidence
                .uncertainty,
            Some(MatchReasonCode::SourceUnavailable)
        );
    }

    #[test]
    fn full_corpus_bm25_preserves_global_statistics_and_binary_ties() {
        let selected = target("NB");
        let other = target("CM");
        let selected_docs = vec![
            document(&selected, "01:198:111", 'a', "needle"),
            document(&selected, "01:198:112", 'b', "needle needle b"),
        ];
        let selected_only = PreparedFtsIndex::build(&selected_docs).expect("selected FTS");
        let tokens = CourseTextSearchTokens::try_new(&["needle".to_owned()]).expect("tokens");
        let selected_order = selected_only
            .search(&selected, 1, &tokens)
            .expect("selected search")
            .into_iter()
            .map(|hit| hit.key.group().course_string().as_str().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(selected_order, ["01:198:111", "01:198:112"]);

        let mut full_docs = selected_docs;
        for ordinal in 0..20_u16 {
            full_docs.push(document(
                &other,
                &format!("50:999:{ordinal:03}"),
                'c',
                "x ".repeat(200),
            ));
        }
        let full = PreparedFtsIndex::build(&full_docs).expect("global FTS");
        let full_order = full
            .search(&selected, 1, &tokens)
            .expect("global search")
            .into_iter()
            .map(|hit| hit.key.group().course_string().as_str().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(full_order, ["01:198:112", "01:198:111"]);
    }

    #[test]
    fn full_and_open_barriers_preserve_old_arc_and_close_new_admission() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let (sender, _receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: PublicationLifecycle::default(),
        };

        let full = demand.begin_publication().expect("full barrier");
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        // The zero-wait entry points must never drift apart.
        assert!(matches!(
            registry.snapshot_within(StdDuration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        drop(full);
        assert!(Arc::ptr_eq(
            registry.snapshot().expect("restored").generation(),
            &old
        ));
        assert!(Arc::ptr_eq(
            registry
                .snapshot_within(StdDuration::ZERO)
                .expect("restored via zero wait")
                .generation(),
            &old
        ));

        let open = demand
            .begin_open_publication(target.clone())
            .expect("open barrier");
        let conservative = registry.snapshot().expect("conservative generation");
        assert_eq!(
            conservative.forced_open_unavailable(),
            &BTreeSet::from([target.clone()])
        );
        assert!(Arc::ptr_eq(conservative.generation(), &old));
        let conservative_zero_wait = registry
            .snapshot_within(StdDuration::ZERO)
            .expect("conservative generation via zero wait");
        assert_eq!(
            conservative_zero_wait.forced_open_unavailable(),
            conservative.forced_open_unavailable()
        );
        assert!(Arc::ptr_eq(conservative_zero_wait.generation(), &old));
        drop(open);
        assert!(Arc::ptr_eq(
            registry.snapshot().expect("rolled back").generation(),
            &old
        ));
    }

    #[test]
    fn publication_ticket_sets_restore_nested_full_and_open_in_both_orders() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let full_epoch = registry.mark_full_dirty(None).expect("full epoch");
        let open_admission = registry.mark_open_dirty(&target).expect("open epoch");
        registry.rollback_full_dirty(full_epoch);
        let binding = registry.snapshot().expect("Open remains conservative");
        assert!(Arc::ptr_eq(binding.generation(), &old));
        assert_eq!(
            binding.forced_open_unavailable(),
            &BTreeSet::from([target.clone()])
        );
        registry.rollback_open_dirty(&target, open_admission);
        assert!(Arc::ptr_eq(
            registry.snapshot().expect("both rolled back").generation(),
            &old
        ));

        let open_admission = registry.mark_open_dirty(&target).expect("open epoch");
        let full_epoch = registry.mark_full_dirty(None).expect("nested full epoch");
        registry.rollback_open_dirty(&target, open_admission);
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        registry.rollback_full_dirty(full_epoch);
        assert!(Arc::ptr_eq(
            registry.snapshot().expect("reverse rollback").generation(),
            &old
        ));

        let first = registry.mark_full_dirty(None).expect("first full");
        let second = registry.mark_full_dirty(None).expect("second full");
        registry.rollback_full_dirty(second);
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        registry.rollback_full_dirty(first);
        assert!(Arc::ptr_eq(
            registry
                .snapshot()
                .expect("full stack rollback")
                .generation(),
            &old
        ));
    }

    #[test]
    fn committed_open_ticket_blocks_new_binding_until_the_exact_overlay_is_published() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: PublicationLifecycle::default(),
        };

        let barrier = demand
            .begin_open_publication(target.clone())
            .expect("Open publication barrier");
        let precommit = registry.snapshot().expect("precommit conservative Arc");
        assert!(Arc::ptr_eq(precommit.generation(), &old));
        assert_eq!(
            precommit.forced_open_unavailable(),
            &BTreeSet::from([target.clone()])
        );
        barrier.commit();
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(matches!(
            registry.snapshot_within(StdDuration::ZERO),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert_eq!(
            registry.snapshot_wait_timeouts(),
            0,
            "a zero wait is a miss, not a timed-out wait"
        );
        let epoch = match receiver.try_recv().expect("committed rebuild demand") {
            PreparedRebuildRequest::Open(request_target, epoch) => {
                assert_eq!(request_target, target);
                epoch
            }
            other => panic!("unexpected request: {other:?}"),
        };

        let published = registry
            .publish_if_unchanged(Some(&old), dummy_snapshot(&target, 8, 9, None))
            .expect("publish rebuilt Open overlay");
        registry.clear_open_tickets(&target, &BTreeSet::from([epoch]), None);
        let admitted = registry.snapshot().expect("rebuilt snapshot admitted");
        assert!(Arc::ptr_eq(admitted.generation(), &published));
        assert!(Arc::ptr_eq(
            registry
                .snapshot_within(StdDuration::ZERO)
                .expect("rebuilt snapshot admitted via zero wait")
                .generation(),
            &published
        ));
        assert_eq!(
            admitted
                .open_vector(std::slice::from_ref(&target))
                .expect("vector")[0]
                .observation_sequence,
            8
        );
        assert_eq!(
            old.open_vector(std::slice::from_ref(&target))
                .expect("old vector")[0]
                .observation_sequence,
            7
        );
    }

    fn dead_channel_demand(
        registry: &Arc<PreparedServingRegistry>,
    ) -> PreparedServingRebuildDemand {
        let (sender, _receiver) = mpsc::unbounded_channel();
        PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(registry),
            lifecycle: PublicationLifecycle::default(),
        }
    }

    #[test]
    fn snapshot_within_returns_immediately_when_admission_is_open() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let started = Instant::now();
        let binding = registry
            .snapshot_within(StdDuration::from_secs(1))
            .expect("open admission binds without waiting");
        assert!(Arc::ptr_eq(binding.generation(), &old));
        assert!(Arc::ptr_eq(
            binding.generation(),
            registry.snapshot().expect("zero-wait twin").generation()
        ));
        assert!(binding.forced_open_unavailable().is_empty());
        assert!(
            started.elapsed() < StdDuration::from_millis(200),
            "an open registry must not park the caller"
        );
        assert_eq!(registry.snapshot_wait_timeouts(), 0);
    }

    #[test]
    fn snapshot_within_waits_for_committed_open_ticket_to_clear() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: PublicationLifecycle::default(),
        };
        demand
            .begin_open_publication(target.clone())
            .expect("Open publication barrier")
            .commit();
        let epoch = match receiver.try_recv().expect("committed rebuild demand") {
            PreparedRebuildRequest::Open(_, epoch) => epoch,
            other => panic!("unexpected request: {other:?}"),
        };
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));

        let clearing_registry = Arc::clone(&registry);
        let clearing_target = target.clone();
        let next = dummy_snapshot(&target, 8, 9, None);
        let clearing_old = Arc::clone(&old);
        let (start, start_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            start_rx.recv().unwrap();
            std::thread::sleep(StdDuration::from_millis(50));
            let published = clearing_registry
                .publish_if_unchanged(Some(&clearing_old), next)
                .expect("publish rebuilt Open overlay");
            clearing_registry.clear_open_tickets(&clearing_target, &BTreeSet::from([epoch]), None);
            published
        });

        let started = Instant::now();
        start.send(()).unwrap();
        let admitted = registry
            .snapshot_within(StdDuration::from_secs(2))
            .expect("the wait ends when the worker clears the ticket");
        let waited = started.elapsed();
        let published = worker.join().expect("clearing thread");
        assert!(
            Arc::ptr_eq(admitted.generation(), &published),
            "the waiter binds the NEW generation"
        );
        assert!(!Arc::ptr_eq(admitted.generation(), &old));
        assert_eq!(
            admitted
                .open_vector(std::slice::from_ref(&target))
                .expect("vector")[0]
                .observation_sequence,
            8
        );
        assert!(
            waited >= StdDuration::from_millis(40) && waited < StdDuration::from_secs(2),
            "waited {waited:?}"
        );
        assert_eq!(registry.snapshot_wait_timeouts(), 0);
    }

    #[test]
    fn snapshot_within_times_out_with_snapshot_rebuilding_when_ticket_persists() {
        let target = target("NB");
        let (registry, _old) = published_registry(&target);
        let demand = dead_channel_demand(&registry);
        demand
            .begin_open_publication(target.clone())
            .expect("Open publication barrier")
            .commit();

        let started = Instant::now();
        let result = registry.snapshot_within(StdDuration::from_millis(50));
        let waited = started.elapsed();
        assert!(matches!(
            result,
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(
            waited >= StdDuration::from_millis(50) && waited < StdDuration::from_millis(500),
            "waited {waited:?}"
        );
        assert_eq!(registry.snapshot_wait_timeouts(), 1);
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert_eq!(
            registry.snapshot_wait_timeouts(),
            1,
            "a zero-wait miss is not a timed-out wait"
        );
    }

    #[test]
    fn snapshot_within_waits_through_full_ticket_and_rollback_wakes_waiters() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let full_epoch = registry
            .mark_full_dirty(None)
            .expect("Precommit full ticket");
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));

        let rollback_registry = Arc::clone(&registry);
        let rollback = std::thread::spawn(move || {
            std::thread::sleep(StdDuration::from_millis(50));
            rollback_registry.rollback_full_dirty(full_epoch);
        });
        let started = Instant::now();
        let restored = registry
            .snapshot_within(StdDuration::from_secs(2))
            .expect("rollback wakes the waiter");
        let waited = started.elapsed();
        rollback.join().expect("rollback thread");
        assert!(Arc::ptr_eq(restored.generation(), &old));
        assert!(
            waited >= StdDuration::from_millis(40) && waited < StdDuration::from_secs(2),
            "waited {waited:?}"
        );

        // A Precommit Open ticket never blocks: it only masks its target.
        let admission = registry
            .mark_open_dirty(&target)
            .expect("Precommit open ticket");
        let started = Instant::now();
        let masked = registry
            .snapshot_within(StdDuration::from_secs(2))
            .expect("Precommit Open admits conservatively");
        assert!(started.elapsed() < StdDuration::from_millis(200));
        assert!(Arc::ptr_eq(masked.generation(), &old));
        assert_eq!(
            masked.forced_open_unavailable(),
            &BTreeSet::from([target.clone()])
        );
        registry.rollback_open_dirty(&target, admission);
        let unmasked = registry
            .snapshot_within(StdDuration::from_secs(2))
            .expect("rolled back");
        assert!(unmasked.forced_open_unavailable().is_empty());
        assert_eq!(registry.snapshot_wait_timeouts(), 0);
    }

    #[test]
    fn snapshot_within_does_not_wait_when_no_generation_is_published() {
        let registry = Arc::new(PreparedServingRegistry::default());
        let started = Instant::now();
        assert!(matches!(
            registry.snapshot_within(StdDuration::from_secs(5)),
            Err(PreparedServingError::SnapshotUnavailable)
        ));
        assert!(started.elapsed() < StdDuration::from_millis(200));

        // Even behind a committed ticket: nothing can be waited for.
        let target = target("NB");
        let demand = dead_channel_demand(&registry);
        demand
            .begin_open_publication(target)
            .expect("Open publication barrier")
            .commit();
        let started = Instant::now();
        assert!(matches!(
            registry.snapshot_within(StdDuration::from_secs(5)),
            Err(PreparedServingError::SnapshotUnavailable)
        ));
        assert!(started.elapsed() < StdDuration::from_millis(200));
        assert_eq!(registry.snapshot_wait_timeouts(), 0);
    }

    #[test]
    fn closing_the_registry_wakes_waiters_and_fails_fast_afterwards() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let demand = dead_channel_demand(&registry);
        demand
            .begin_open_publication(target.clone())
            .expect("Open publication barrier")
            .commit();

        let closing_registry = Arc::clone(&registry);
        let closer = std::thread::spawn(move || {
            std::thread::sleep(StdDuration::from_millis(50));
            closing_registry.close();
        });
        let started = Instant::now();
        let result = registry.snapshot_within(StdDuration::from_secs(5));
        let waited = started.elapsed();
        closer.join().expect("closing thread");
        assert!(matches!(
            result,
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(
            waited >= StdDuration::from_millis(40) && waited < StdDuration::from_secs(2),
            "close must release the waiter well before its timeout; waited {waited:?}"
        );
        assert_eq!(
            registry.snapshot_wait_timeouts(),
            0,
            "a close-released waiter did not time out"
        );

        // Closed and still blocked: fail fast, no wait at all.
        let started = Instant::now();
        assert!(matches!(
            registry.snapshot_within(StdDuration::from_secs(5)),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        assert!(started.elapsed() < StdDuration::from_millis(200));

        // Closed only affects waiting: the last-good generation still binds
        // once nothing blocks admission.
        let dirty_epoch = registry
            .dirty
            .lock()
            .expect("dirty state")
            .open_epochs
            .get(&target)
            .and_then(|epochs| epochs.keys().next().copied())
            .expect("committed epoch");
        registry.clear_open_tickets(&target, &BTreeSet::from([dirty_epoch]), None);
        assert!(Arc::ptr_eq(
            registry
                .snapshot_within(StdDuration::from_secs(1))
                .expect("closed registry still serves its LKG")
                .generation(),
            &old
        ));
        registry.reopen(&demand.sender);
        assert!(!registry.closed.load(Ordering::Relaxed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn file_backed_worker_publication_barrier_preserves_pinned_generation_without_mixing() {
        let directory = tempfile::tempdir().expect("worker temp directory");
        let database = directory.path().join("prepared-worker.sqlite");
        let target = target("NB");
        let mut initial_storage = OperationalStorage::open(database).expect("file-backed storage");
        publish_worker_catalog(
            &mut initial_storage,
            &target,
            60,
            "Prepared worker interleaving",
        );
        publish_worker_open(&mut initial_storage, &target, 70, true);
        let storage = Arc::new(Mutex::new(initial_storage));

        let now = OffsetDateTime::from_unix_timestamp(1_784_289_602).expect("fixed 2026-07-17");
        let policy =
            RefreshPolicy::try_new(StdDuration::from_secs(600), GeneralOpenInterval::public())
                .expect("worker policy");
        let policy_provider = crate::FixedRefreshPolicyProvider::new(policy);
        let open_runtime = Arc::new(OpenRuntimeSnapshotRegistry::default());
        let build_runtime =
            SharedRuntimeContext::new(OpenCounterAudience::Public, move || now, policy_provider);
        let initial = {
            let mut storage = storage.lock().expect("initial storage lock");
            build_prepared_serving_snapshot(
                &mut storage,
                &build_runtime,
                &open_runtime,
                ServiceRuntimeV1::Public,
            )
            .expect("initial prepared generation")
        };
        let registry = Arc::new(PreparedServingRegistry::default());
        let old = registry
            .publish_if_unchanged(None, initial)
            .expect("publish initial generation");
        let old_foundation = Arc::clone(&old.foundation);
        let old_vector = old
            .open_vector(std::slice::from_ref(&target))
            .expect("old vector");

        let worker = PreparedServingRebuildRuntime::spawn(
            Arc::clone(&storage),
            policy_provider,
            OpenCounterAudience::Public,
            Arc::clone(&open_runtime),
            Arc::clone(&registry),
        );
        let demand = worker.demand();

        let mut input = FilterValuesInputV1::for_term(TermId::try_from("92026").unwrap());
        input.campuses = Vec::new();
        let request = CourseQueryRequestV1 {
            filters: FilterRequestV1::new(
                NormalizedFilterValuesV1::try_new(input).expect("neutral worker filters"),
            ),
            page: PageRequestV1::default(),
            sort: CourseSortV1::default(),
        };
        let old_binding = registry.snapshot().expect("pin old route binding");
        let old_response = crate::PreparedQueryService::from_binding(&old_binding)
            .course_search(std::slice::from_ref(&target), &request, now)
            .expect("old prepared route");
        assert_eq!(
            old_response.items[0].variants[0].sections[0].open.state,
            LiveOpenStateV1::Open
        );

        let barrier = demand
            .begin_open_publication(target.clone())
            .expect("install publication barrier");
        let precommit = registry
            .snapshot()
            .expect("precommit binding remains admitted");
        assert!(Arc::ptr_eq(precommit.generation(), &old));
        assert_eq!(
            precommit.forced_open_unavailable(),
            &BTreeSet::from([target.clone()])
        );
        let precommit_response = crate::PreparedQueryService::from_binding(&precommit)
            .course_search(std::slice::from_ref(&target), &request, now)
            .expect("precommit forced-unavailable route");
        assert_eq!(
            precommit_response.items[0].variants[0].sections[0]
                .open
                .uncertainty,
            Some(MatchReasonCode::SourceUnavailable)
        );

        {
            let mut storage = storage.lock().expect("authoritative writer lock");
            publish_worker_open(&mut storage, &target, 72, false);
        }
        barrier.commit();
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));

        // A request path parks on the committed ticket exactly the way the
        // HTTP surface does (a blocking-pool thread) and is released by the
        // real worker's clear_open_tickets, bound to the generation it built.
        let waiting_registry = Arc::clone(&registry);
        let new_binding = tokio::task::spawn_blocking(move || {
            waiting_registry.snapshot_within(StdDuration::from_secs(5))
        })
        .await
        .expect("waiting task")
        .expect("worker must clear the committed ticket within the admission wait");
        assert!(!Arc::ptr_eq(new_binding.generation(), &old));
        assert_eq!(registry.snapshot_wait_timeouts(), 0);
        assert!(Arc::ptr_eq(
            registry
                .snapshot()
                .expect("zero-wait binding after the worker cleared")
                .generation(),
            new_binding.generation()
        ));
        let new = new_binding.generation();
        assert!(Arc::ptr_eq(&new.foundation, &old_foundation));
        let new_vector = new
            .open_vector(std::slice::from_ref(&target))
            .expect("new vector");
        assert_eq!(
            new_vector[0].catalog_content_version,
            old_vector[0].catalog_content_version
        );
        assert!(new_vector[0].observation_sequence > old_vector[0].observation_sequence);

        let new_response = crate::PreparedQueryService::from_binding(&new_binding)
            .course_search(std::slice::from_ref(&target), &request, now)
            .expect("new prepared route");
        assert_eq!(
            new_response.items[0].variants[0].sections[0].open.state,
            LiveOpenStateV1::Closed
        );
        let old_after_publish = crate::PreparedQueryService::from_binding(&old_binding)
            .course_search(std::slice::from_ref(&target), &request, now)
            .expect("pinned old route completes after replacement");
        assert_eq!(
            old_after_publish.items[0].variants[0].sections[0]
                .open
                .state,
            LiveOpenStateV1::Open
        );
        assert_eq!(
            serde_json::to_value(old_after_publish).unwrap(),
            serde_json::to_value(old_response).unwrap(),
            "the pinned request never observes a mixed generation"
        );

        worker.shutdown().await;
    }

    #[test]
    fn inverted_open_commit_order_clears_only_the_built_ticket() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: PublicationLifecycle::default(),
        };
        let first = demand
            .begin_open_publication(target.clone())
            .expect("first barrier");
        let second = demand
            .begin_open_publication(target.clone())
            .expect("second barrier");

        second.commit();
        let second_epoch = match receiver.try_recv().expect("second demand") {
            PreparedRebuildRequest::Open(_, epoch) => epoch,
            other => panic!("unexpected request: {other:?}"),
        };
        let failed = registry
            .publish_if_unchanged(
                Some(&old),
                dummy_snapshot(&target, 7, 9, Some(MatchReasonCode::SourceUnavailable)),
            )
            .expect("publish later failed attempt");
        registry.clear_open_tickets(&target, &BTreeSet::from([second_epoch]), None);
        let precommit = registry
            .snapshot()
            .expect("first precommit remains conservative");
        assert_eq!(
            precommit
                .open_vector(std::slice::from_ref(&target))
                .expect("vector")[0]
                .attempt_sequence,
            9
        );

        first.commit();
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        let first_epoch = match receiver.try_recv().expect("first demand") {
            PreparedRebuildRequest::Open(_, epoch) => epoch,
            other => panic!("unexpected request: {other:?}"),
        };
        let recovered = registry
            .publish_if_unchanged(Some(&failed), dummy_snapshot(&target, 8, 10, None))
            .expect("publish recovered attempt");
        registry.clear_open_tickets(&target, &BTreeSet::from([first_epoch]), None);
        assert!(Arc::ptr_eq(
            registry
                .snapshot()
                .expect("recovered admitted")
                .generation(),
            &recovered
        ));
    }

    #[test]
    fn three_target_open_tickets_and_full_ticket_remain_fail_closed_until_each_build_completes() {
        let targets = [target("NB"), target("NK"), target("CM")];
        let registry = Arc::new(PreparedServingRegistry::default());
        let old = registry
            .publish_if_unchanged(
                None,
                dummy_snapshot_many(&[
                    (targets[0].clone(), 7, 8, None),
                    (targets[1].clone(), 7, 8, None),
                    (targets[2].clone(), 7, 8, None),
                ]),
            )
            .expect("publish three-target fixture");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: PublicationLifecycle::default(),
        };
        let open = targets
            .iter()
            .cloned()
            .map(|target| demand.begin_open_publication(target).expect("Open barrier"))
            .collect::<Vec<_>>();
        let full = demand.begin_publication().expect("full barrier");
        for barrier in open {
            barrier.commit();
        }
        full.commit();
        let mut open_epochs = BTreeMap::<TermCampusKey, BTreeSet<u64>>::new();
        let mut full_epoch = None;
        for _ in 0..4 {
            match receiver.try_recv().expect("publication demand") {
                PreparedRebuildRequest::Open(target, epoch) => {
                    open_epochs.entry(target).or_default().insert(epoch);
                }
                PreparedRebuildRequest::Full(epoch) => full_epoch = Some(epoch),
                PreparedRebuildRequest::Shutdown => panic!("unexpected shutdown"),
            }
        }
        let foundation = registry
            .publish_if_unchanged(
                Some(&old),
                dummy_snapshot_many(&[
                    (targets[0].clone(), 7, 8, None),
                    (targets[1].clone(), 7, 8, None),
                    (targets[2].clone(), 7, 8, None),
                ]),
            )
            .expect("publish full rebuild");
        registry.clear_full_tickets(&BTreeSet::from([full_epoch.expect("full epoch")]));
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        let overlays = registry
            .publish_if_unchanged(
                Some(&foundation),
                dummy_snapshot_many(&[
                    (targets[0].clone(), 8, 9, None),
                    (targets[1].clone(), 9, 10, None),
                    (targets[2].clone(), 10, 11, None),
                ]),
            )
            .expect("publish Open rebuild");
        for (target, epochs) in &open_epochs {
            registry.clear_open_tickets(target, epochs, None);
        }
        let admitted = registry.snapshot().expect("all tickets completed");
        assert!(Arc::ptr_eq(admitted.generation(), &overlays));
        assert_eq!(
            admitted
                .open_vector(&targets)
                .expect("ordered three-target vector")
                .iter()
                .map(|entry| entry.observation_sequence)
                .collect::<Vec<_>>(),
            [8, 9, 10]
        );
    }

    #[test]
    fn promoting_open_tickets_preserves_target_scope_and_other_exact_epochs() {
        let a = target("NB");
        let b = target("NK");
        let c = target("CM");
        let (registry, _) = published_registry(&a);
        let (sender, _receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            registry: registry.clone(),
            sender,
            lifecycle: PublicationLifecycle::default(),
        };
        let first = registry.mark_open_dirty(&a).unwrap();
        registry
            .commit_open_dirty(&a, first.epoch, true, &demand.sender)
            .unwrap();
        let second = demand.begin_open_publication(a.clone()).unwrap();
        let other = registry.mark_open_dirty(&b).unwrap();
        registry
            .commit_open_dirty(&b, other.epoch, true, &demand.sender)
            .unwrap();
        let full = registry
            .promote_open_tickets_to_full(&BTreeMap::from([(
                a.clone(),
                BTreeSet::from([first.epoch]),
            )]))
            .unwrap();
        let bind = |key: &TermCampusKey, read| {
            registry.snapshot_for(Some(std::slice::from_ref(key)), read, StdDuration::ZERO)
        };
        assert!(bind(&a, PreparedRead::Catalog).is_err());
        assert!(
            registry
                .snapshot_for(None, PreparedRead::Catalog, StdDuration::ZERO)
                .is_err()
        );
        // This fixture has no ready Catalog for B. Its first committed Open
        // also gates the dictionary until readiness is published.
        assert!(bind(&b, PreparedRead::Catalog).is_err());
        assert!(bind(&b, PreparedRead::CatalogAndOpen).is_err());
        assert_eq!(
            bind(&c, PreparedRead::CatalogAndOpen)
                .unwrap()
                .forced_open_unavailable(),
            &BTreeSet::from([a.clone(), b.clone()])
        );
        registry.clear_full_tickets(&full);
        assert!(bind(&a, PreparedRead::CatalogAndOpen).is_ok());
        assert!(registry.snapshot().is_err());
        let global = demand.begin_publication().unwrap();
        assert!(bind(&c, PreparedRead::Catalog).is_err());
        assert!(bind(&c, PreparedRead::CatalogAndOpen).is_err());
        drop(global);
        drop(second);
        registry.clear_open_tickets(&b, &BTreeSet::from([other.epoch]), None);
        assert!(
            registry
                .snapshot()
                .unwrap()
                .forced_open_unavailable()
                .is_empty()
        );
    }

    #[test]
    fn a_precommit_catalog_ticket_finishing_after_reopen_reaches_the_current_worker() {
        let a = target("NB");
        let (registry, _) = published_registry(&a);
        let (sender, mut original) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            registry: registry.clone(),
            sender,
            lifecycle: PublicationLifecycle::default(),
        };
        let original_worker = registry.reopen(&demand.sender);
        let late = demand.begin_target_publication(a).unwrap();
        registry.close_worker(original_worker);
        let (next, mut current) = mpsc::unbounded_channel();
        registry.reopen(&next);
        registry.close_worker(original_worker);
        assert!(!registry.closed.load(Ordering::Acquire));
        late.commit();
        let PreparedRebuildRequest::Full(epoch) = current.try_recv().unwrap() else {
            panic!("Catalog ticket expected")
        };
        assert!(original.try_recv().is_err());
        assert!(registry.snapshot().is_err());
        registry.clear_full_tickets(&BTreeSet::from([epoch]));
        assert!(registry.snapshot().is_ok());
    }

    #[test]
    fn inverted_full_commits_and_open_to_full_promotion_preserve_newer_exact_tickets() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: PublicationLifecycle::default(),
        };
        let first = demand.begin_publication().expect("first full barrier");
        let second = demand.begin_publication().expect("second full barrier");
        second.commit();
        let second_epoch = match receiver.try_recv().expect("second full demand") {
            PreparedRebuildRequest::Full(epoch) => epoch,
            other => panic!("unexpected request: {other:?}"),
        };
        let second_build = registry
            .publish_if_unchanged(Some(&old), dummy_snapshot(&target, 7, 8, None))
            .expect("second full build");
        registry.clear_full_tickets(&BTreeSet::from([second_epoch]));
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        first.commit();
        let first_epoch = match receiver.try_recv().expect("first full demand") {
            PreparedRebuildRequest::Full(epoch) => epoch,
            other => panic!("unexpected request: {other:?}"),
        };
        let first_build = registry
            .publish_if_unchanged(Some(&second_build), dummy_snapshot(&target, 7, 8, None))
            .expect("first full build");
        registry.clear_full_tickets(&BTreeSet::from([first_epoch]));
        assert!(Arc::ptr_eq(
            registry
                .snapshot()
                .expect("both full tickets complete")
                .generation(),
            &first_build
        ));

        let older = registry.mark_open_dirty(&target).expect("older Open");
        registry
            .commit_open_dirty(&target, older.epoch, true, &demand.sender)
            .expect("commit older Open");
        let newer = registry.mark_open_dirty(&target).expect("newer Open");
        registry
            .commit_open_dirty(&target, newer.epoch, true, &demand.sender)
            .expect("commit newer Open");
        let promoted = registry
            .promote_open_tickets_to_full(&BTreeMap::from([(
                target.clone(),
                BTreeSet::from([older.epoch]),
            )]))
            .expect("promote only older Open ticket");
        registry.clear_full_tickets(&promoted);
        assert!(matches!(
            registry.snapshot(),
            Err(PreparedServingError::SnapshotRebuilding)
        ));
        registry.clear_open_tickets(&target, &BTreeSet::from([newer.epoch]), None);
        assert!(registry.snapshot().is_ok());
    }

    #[test]
    fn shutdown_admission_wait_is_bounded_and_capacity_one_metrics_are_exact() {
        let target = target("NB");
        let (registry, first) = published_registry(&target);
        let replacement = registry
            .publish_if_unchanged(Some(&first), dummy_snapshot(&target, 8, 9, None))
            .expect("replace capacity-one slot");
        assert_eq!(registry.publishes.load(Ordering::Relaxed), 2);
        assert_eq!(registry.replacements.load(Ordering::Relaxed), 1);
        assert_eq!(registry.evictions.load(Ordering::Relaxed), 1);
        assert!(Arc::ptr_eq(
            registry.snapshot().expect("hit").generation(),
            &replacement
        ));
        assert_eq!(registry.hits.load(Ordering::Relaxed), 1);

        let (sender, _receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: PublicationLifecycle::default(),
        };
        let barrier = demand.begin_publication().expect("active admission");
        assert!(
            !demand.lifecycle.stop_and_wait(std::time::Duration::ZERO),
            "zero-time shutdown drain must return instead of waiting"
        );
        drop(barrier);
        assert!(
            demand.lifecycle.stop_and_wait(std::time::Duration::ZERO),
            "rolled-back admission drains deterministically"
        );
        assert!(Arc::ptr_eq(
            registry
                .snapshot()
                .expect("rollback keeps replacement")
                .generation(),
            &replacement
        ));
    }

    #[test]
    fn same_observation_sequence_tracks_later_failure_attempt_generation() {
        let target = target("NB");
        let old = dummy_snapshot(&target, 11, 12, None);
        let failed = dummy_snapshot(&target, 11, 13, Some(MatchReasonCode::SourceUnavailable));
        let old_vector = old
            .open_vector(std::slice::from_ref(&target))
            .expect("old vector");
        let failed_vector = failed
            .open_vector(std::slice::from_ref(&target))
            .expect("failed vector");
        assert_eq!(
            old_vector[0].observation_sequence,
            failed_vector[0].observation_sequence
        );
        assert!(old_vector[0].attempt_sequence < failed_vector[0].attempt_sequence);
    }

    #[test]
    fn stopped_worker_lifecycle_rejects_new_publications_without_dirtying_the_lkg() {
        let target = target("NB");
        let (registry, old) = published_registry(&target);
        let (sender, _receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            sender,
            registry: Arc::clone(&registry),
            lifecycle: PublicationLifecycle::default(),
        };
        assert!(demand.lifecycle.stop_and_wait(std::time::Duration::ZERO));
        assert!(matches!(
            demand.begin_open_publication(target.clone()),
            Err(PreparedServingError::PublicationWorkerUnavailable)
        ));
        assert!(matches!(
            demand.begin_publication(),
            Err(PreparedServingError::PublicationWorkerUnavailable)
        ));
        assert!(Arc::ptr_eq(
            registry.snapshot().expect("unchanged LKG").generation(),
            &old
        ));
    }

    #[test]
    fn commit_after_source_verification_rejects_the_registry_swap() {
        let key = target("NB");
        let (registry, old) = published_registry(&key);
        let revision = registry.commit_revision().unwrap();
        let rebuilt = dummy_snapshot(&key, 7, 8, None);
        let (sender, _receiver) = mpsc::unbounded_channel();
        let demand = PreparedServingRebuildDemand {
            registry: registry.clone(),
            sender,
            lifecycle: Default::default(),
        };
        demand.begin_target_publication(key).unwrap().commit();
        assert!(matches!(
            registry.publish_checked(Some(&old), rebuilt, Some(revision), None),
            Err(PreparedServingError::PublicationChanged)
        ));
        assert!(Arc::ptr_eq(&old, &registry.snapshot_for_rebuild().unwrap()));
    }

    #[tokio::test]
    async fn promoted_open_ticket_reaches_the_successor_after_replay_and_old_guard_exit() {
        let target = TermCampusKey::try_new("72026", "NB").unwrap();
        let mut db = OperationalStorage::open_in_memory().unwrap();
        publish_worker_catalog(&mut db, &target, 60, "handoff catalog");
        let db = Arc::new(Mutex::new(db));
        let now = OffsetDateTime::from_unix_timestamp(1_784_289_602).unwrap();
        let policy = crate::FixedRefreshPolicyProvider::new(
            RefreshPolicy::try_new(StdDuration::from_secs(600), GeneralOpenInterval::public())
                .unwrap(),
        );
        let open = Arc::new(OpenRuntimeSnapshotRegistry::default());
        let routes = crate::SharedProductRoutes::new_with_service_status(
            db.clone(),
            SharedRuntimeContext::new(OpenCounterAudience::Public, move || now, policy),
            open.clone(),
            Arc::new(crate::ServiceStatusRegistry::new(ServiceRuntimeV1::Public)),
        );
        let registry = routes.prepared_serving_registry();
        assert!(!registry.snapshot().unwrap().is_ready(&target));
        let (sender, mut old_rx) = mpsc::unbounded_channel();
        let generation = registry.reopen(&sender);
        let old = PreparedServingRebuildDemand {
            sender,
            registry: registry.clone(),
            lifecycle: Default::default(),
        };
        let guard = PublicationWorkerGuard {
            generation,
            registry: registry.clone(),
            lifecycle: old.lifecycle.clone(),
        };
        let barrier = old.begin_open_publication(target.clone()).unwrap();
        publish_worker_open(&mut db.lock().unwrap(), &target, 63, true);
        barrier.commit();
        let PreparedRebuildRequest::Open(_, epoch) = old_rx.try_recv().unwrap() else {
            panic!("Open work expected")
        };
        // Current-thread executor: the successor has replayed Open but cannot
        // receive its first message until this test yields.
        let next = PreparedServingRebuildRuntime::spawn_with_clock(
            db,
            policy,
            OpenCounterAudience::Public,
            open,
            registry.clone(),
            move || now,
        );
        assert!(next.generation > generation);
        registry
            .promote_open_tickets_to_full(&BTreeMap::from([(
                target.clone(),
                BTreeSet::from([epoch]),
            )]))
            .unwrap();
        drop(guard);
        assert!(!registry.closed.load(Ordering::Acquire));
        let waiting = registry.clone();
        let binding =
            tokio::task::spawn_blocking(move || waiting.snapshot_within(StdDuration::from_secs(4)))
                .await
                .unwrap()
                .unwrap();
        assert!(binding.is_ready(&target));
        assert!(registry.dirty.lock().unwrap().full_epochs.is_empty());
        use crate::RouteExtension;
        let mut input = FilterValuesInputV1::for_term(target.term().clone());
        input.campuses = vec![target.campus().clone()];
        let explicit = CourseQueryRequestV1 {
            filters: FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap()),
            page: Default::default(),
            sort: Default::default(),
        };
        let explicit_response = routes.handle(crate::ExtensionRequest::new(
            crate::RequestMethod::Post,
            crate::PRODUCT_COURSE_SEARCH_PATH,
            None,
            serde_json::to_vec(&bcsp_contracts::HttpRequestEnvelope::new(explicit)).unwrap(),
        ));
        assert_eq!(explicit_response.status(), 200);
        next.shutdown().await;
    }

    #[test]
    fn partitioned_fts_signatures_reuse_only_unchanged_dictionaries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fts-repair.sqlite");
        let nb = target("NB");
        let nk = target("NK");
        let mut db = OperationalStorage::open(&path).unwrap();
        for (key, id) in [(&nb, 10), (&nk, 20)] {
            publish_worker_catalog(&mut db, key, id, "Original vocabulary");
            publish_worker_open(&mut db, key, id + 1, true);
        }
        let db = Arc::new(Mutex::new(db));
        let policy = crate::FixedRefreshPolicyProvider::new(
            RefreshPolicy::try_new(StdDuration::from_secs(600), GeneralOpenInterval::public())
                .unwrap(),
        );
        let now = OffsetDateTime::from_unix_timestamp(1_784_289_602).unwrap();
        let runtime = SharedRuntimeContext::new(OpenCounterAudience::Public, move || now, policy);
        let registry = PreparedServingRegistry::default();
        let open = OpenRuntimeSnapshotRegistry::default();
        let rebuild = || {
            rebuild_prepared_serving_from_access(
                &db,
                &runtime,
                &open,
                ServiceRuntimeV1::Public,
                &registry,
            )
            .unwrap()
        };
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE catalog_course_fts SET document='originaltoken' WHERE target_id='92026/NK'",
                [],
            )
            .unwrap();
        let before = rebuild();
        Connection::open(&path).unwrap().execute("UPDATE catalog_course_fts SET document = 'repairedtoken' WHERE target_id = '92026/NK'", []).unwrap();
        let repaired = rebuild();
        let initial_signature = &before.foundation.fts_signature.by_target[&nk];
        let repaired_signature = &repaired.foundation.fts_signature.by_target[&nk];
        assert_eq!(initial_signature.row_count, repaired_signature.row_count);
        assert_eq!(
            initial_signature.document_bytes,
            repaired_signature.document_bytes
        );
        assert_ne!(initial_signature.sha256, repaired_signature.sha256);
        for key in [&nb, &nk] {
            let old = &before.foundation.catalogs[key];
            let new = &repaired.foundation.catalogs[key];
            assert!(Arc::ptr_eq(&old.catalog, &new.catalog));
            assert_eq!(Arc::ptr_eq(&old.dictionary, &new.dictionary), key == &nb);
            assert_eq!(
                before.foundation.fts_signature.by_target[key]
                    == repaired.foundation.fts_signature.by_target[key],
                key == &nb
            );
        }
        assert!(
            repaired.foundation.catalogs[&nk]
                .dictionary
                .keyword_fts_values
                .contains("repairedtoken")
        );
        assert!(!Arc::ptr_eq(
            &before.foundation.fts,
            &repaired.foundation.fts
        ));
        // Both catalogs, NB's dictionary and the term corpus share allocations.
        let shared_catalogs: u64 = before
            .foundation
            .catalogs
            .values()
            .map(|entry| 4 * entry.catalog_json_bytes + arc_header_bytes())
            .sum();
        let shared_dictionary =
            before.foundation.catalogs[&nb].dictionary_estimated_bytes + arc_header_bytes();
        let shared_term =
            before.foundation.query_corpora["92026"].index_estimated_bytes() + arc_header_bytes();
        assert_eq!(
            repaired.replacement_peak(Some(&before)),
            before.resident_estimated_bytes
                + repaired.resident_estimated_bytes
                + PREPARED_SQLITE_CACHE_BYTE_BUDGET
                - shared_catalogs
                - shared_dictionary
                - shared_term
        );
        assert_eq!(Connection::open(&path).unwrap().execute(
            "UPDATE catalog_derivation_state SET derivation_version = derivation_version + 1 WHERE target_id = '92026/NK'", []),
            Ok(1));
        let restamped = rebuild();
        assert_ne!(
            restamped.foundation.source_generation.targets[&nk].derivation_version,
            repaired.foundation.source_generation.targets[&nk].derivation_version
        );
        assert!(Arc::ptr_eq(
            &restamped.foundation.fts,
            &repaired.foundation.fts
        ));
        assert!(!Arc::ptr_eq(
            &restamped.foundation.catalogs[&nk].dictionary,
            &repaired.foundation.catalogs[&nk].dictionary
        ));
        assert!(Arc::ptr_eq(
            &restamped.foundation.catalogs[&nb].dictionary,
            &repaired.foundation.catalogs[&nb].dictionary
        ));
        let cancellation = PreparedRebuildCancellation::default();
        let mut rows = 0;
        let storage = db.lock().unwrap();
        assert!(matches!(
            scan_fts(&storage, None, Some(&cancellation), false, |_| {
                rows += 1;
                cancellation.request();
                Ok(())
            }),
            Err(PreparedServingError::RebuildCancelled)
        ));
        assert_eq!(rows, 1);
        assert_eq!(
            storage.transaction_state().unwrap(),
            bcsp_operational_storage::StorageTransactionState::None
        );
    }

    #[test]
    fn discovery_and_source_strings_count_toward_the_resident_estimate() {
        let key = target("NB");
        let mut snapshot = dummy_snapshot(&key, 1, 1, None);
        let foundation = Arc::get_mut(&mut snapshot.foundation).unwrap();
        let measure = |f: &PreparedCatalogFoundation| {
            foundation_metadata_bytes(
                &f.discovery,
                &f.source_generation,
                &f.fts_signature,
                &f.discovered_targets,
                &f.unavailable_targets,
                &f.fts_failed_targets,
            )
            .unwrap()
        };
        let before = measure(foundation);
        foundation.source_generation.discovery.semantic_sha256 = Some("a".repeat(4096));
        assert_eq!(measure(foundation) - before, 4096);
        let before_gates = measure(foundation);
        foundation.unavailable_targets.insert(key.clone());
        let with_target_gate = measure(foundation);
        assert!(with_target_gate > before_gates);
        foundation.fts_failed_targets.insert(key.clone());
        assert_eq!(
            measure(foundation) - with_target_gate,
            with_target_gate - before_gates
        );
        let mut db = OperationalStorage::open_in_memory().unwrap();
        publish_worker_catalog(&mut db, &key, 10, "metadata");
        let catalog =
            to_normalized_catalog_v1(&db.published_catalog_snapshot(&key).unwrap().unwrap())
                .unwrap();
        foundation
            .discovery
            .subjects
            .push(bcsp_contracts::CatalogSubjectV1 {
                target: key,
                code: "198".try_into().unwrap(),
                label: bcsp_contracts::CatalogFieldKnowledge::present("d".repeat(8192)),
                provenance: CatalogSubjectProvenanceV1::Catalog {
                    content_version: catalog.content_version,
                    catalog: catalog.provenance,
                },
            });
        assert!(measure(foundation) >= before + 4096 + 4 * 8192);
    }

    #[test]
    fn replacement_peak_deduplicates_all_pinned_generations_and_enforces_the_single_generation_budget()
     {
        let key = target("NB");
        let size = 300 * 1024 * 1024;
        let mut first = dummy_snapshot(&key, 1, 1, None);
        Arc::get_mut(&mut first.foundation)
            .unwrap()
            .resident_estimated_bytes = size;
        first.resident_estimated_bytes = size;
        let registry = PreparedServingRegistry::default();
        let old = registry.publish_if_unchanged(None, first).unwrap();
        let mut unchanged = dummy_snapshot(&key, 2, 2, None);
        unchanged.foundation = old.foundation.clone();
        unchanged.resident_estimated_bytes = size;
        assert_eq!(unchanged.replacement_peak(Some(&old)), size);
        let shared = registry
            .publish_if_unchanged(Some(&old), unchanged)
            .unwrap();
        let mut independent = dummy_snapshot(&key, 3, 3, None);
        Arc::get_mut(&mut independent.foundation)
            .unwrap()
            .resident_estimated_bytes = size;
        independent.resident_estimated_bytes = size;
        let peak = independent.replacement_peak(Some(&shared));
        assert!(peak >= 2 * size);
        let second = registry
            .publish_if_unchanged(Some(&shared), independent)
            .unwrap();
        let mut third = dummy_snapshot(&key, 4, 4, None);
        Arc::get_mut(&mut third.foundation)
            .unwrap()
            .resident_estimated_bytes = size;
        third.resident_estimated_bytes = size;
        let third = registry.publish_if_unchanged(Some(&second), third).unwrap();
        let peak = live_resident_peak(
            [
                old.as_ref(),
                shared.as_ref(),
                second.as_ref(),
                third.as_ref(),
            ]
            .into_iter(),
        );
        assert_eq!(peak, 3 * size + 2 * PREPARED_SQLITE_CACHE_BYTE_BUDGET);
        assert_eq!(registry.dirty.lock().unwrap().live_snapshots.len(), 4);
        drop(old);
        drop(second);
        let mut next = dummy_snapshot(&key, 5, 5, None);
        next.foundation = third.foundation.clone();
        next.resident_estimated_bytes = size;
        let next = registry.publish_if_unchanged(Some(&third), next).unwrap();
        assert_eq!(registry.dirty.lock().unwrap().live_snapshots.len(), 3);
        let mut oversized = dummy_snapshot(&key, 6, 6, None);
        oversized.resident_estimated_bytes = PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET + 1;
        assert!(matches!(
            registry.publish_if_unchanged(Some(&next), oversized),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
        assert!(Arc::ptr_eq(&registry.snapshot().unwrap().snapshot, &next));
        assert!(PREPARED_RESIDENT_HIGH_WATERMARK.load(Ordering::Relaxed) >= peak);
    }

    #[test]
    fn fts_prefix_reuse_handles_late_damage_and_exact_chunk_truncation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("chunks.sqlite");
        let db = OperationalStorage::open(&path).unwrap();
        let writer = Connection::open(&path).unwrap();
        for id in 1..=130 {
            let owner = if id == 1 || id == 130 {
                "92026/NK"
            } else {
                "92026/NB"
            };
            writer.execute("INSERT INTO catalog_course_fts(target_id, course_string, fingerprint, content_version, document)
                VALUES (?1,'01:198:111',?2,1,?3)",params![owner,format!("v1:{id:064x}"),format!("term{id}")]).unwrap();
        }
        let (base, _) = prepare_immutable_fts(&db, None, false, None).unwrap();
        let (same, _) = prepare_immutable_fts(&db, Some(&base), false, None).unwrap();
        assert!(Arc::ptr_eq(&base, &same));
        let nk = target("NK");
        let nb = target("NB");
        writer
            .execute(
                "UPDATE catalog_course_fts SET document='tail' WHERE rowid=129",
                [],
            )
            .unwrap();
        let (changed, _) = prepare_immutable_fts(&db, Some(&base), false, None).unwrap();
        assert!(changed.term_exists(&nb, 1, "term128").unwrap());
        assert!(changed.term_exists(&nb, 1, "tail").unwrap());
        assert!(base.term_exists(&nb, 1, "term129").unwrap());
        writer
            .execute(
                "UPDATE catalog_course_fts SET fingerprint='broken' WHERE rowid=130",
                [],
            )
            .unwrap();
        let (partial, report) = prepare_immutable_fts(&db, Some(&changed), true, None).unwrap();
        let report = report.unwrap();
        assert_eq!(report, db.verify_course_fts(true, || Ok(())).unwrap());
        assert_eq!(report.failed_targets, BTreeSet::from([nk.clone()]));
        assert!(
            partial.term_set(&nk, 1).unwrap().is_empty(),
            "discard even the owner's rows copied from the first chunk"
        );
        assert_eq!(report.signatures.corpus.row_count, 128);
        assert!(partial.term_exists(&nb, 1, "tail").unwrap());
        assert!(prepare_immutable_fts(&db, None, false, None).is_err());
        writer
            .execute("DELETE FROM catalog_course_fts WHERE rowid>128", [])
            .unwrap();
        let (truncated, _) = prepare_immutable_fts(&db, Some(&base), false, None).unwrap();
        assert!(!Arc::ptr_eq(&truncated, &base));
        assert!(truncated.term_exists(&nk, 1, "term1").unwrap());
        assert!(!truncated.term_exists(&nb, 1, "term129").unwrap());
        assert_eq!(
            db.transaction_state().unwrap(),
            bcsp_operational_storage::StorageTransactionState::None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_catalog_worker_admits_republication_and_v2_with_pinned_generations() {
        const MIB: u64 = 1024 * 1024;
        let nb = target("NB");
        let nk = target("NK");
        let storage = Arc::new(Mutex::new(OperationalStorage::open_in_memory().unwrap()));
        let command = |target: &TermCampusKey, notes_mib: usize, title: &str, id| {
            // Each campus has its own transport body. Unit notes contribute to
            // the resident Catalog estimate without growing the keyword vocabulary.
            let body = serde_json::to_vec(&[json!({
                "campusCode":target.campus(), "subject":"198","courseNumber":"111","courseString":"01:198:111",
                "title":title,"unitNotes":"n".repeat(notes_mib * 1024 * 1024),
                "sections":[{"campusCode":target.campus(),"index":"10001","number":"01","meetingTimes":[]}]
            })])
            .unwrap();
            assert!(body.len() <= bcsp_rutgers_client::CATALOG_MAX_DECODED_BYTES);
            let courses = decode_catalog_payload(&body).unwrap();
            let source =
                SourceProvenance::from_body("LARGE_FIXTURE", "2026-07-18T00:00:00Z", &body);
            drop(body);
            let catalog = normalize_target(target.clone(), courses, source).unwrap();
            to_catalog_refresh_command(
                &catalog,
                trace(id),
                "2026-07-18T00:00:00Z",
                "2026-07-18T00:00:01Z",
            )
            .unwrap()
        };
        let publish = |cmd| {
            storage
                .lock()
                .unwrap()
                .apply_catalog_refresh(
                    cmd,
                    EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
                    bcsp_catalog::CATALOG_DERIVATION_VERSION,
                )
                .unwrap()
        };
        let mut first = command(&nb, 62, "First catalog", 10);
        assert!(matches!(
            publish(first.clone()),
            PublishOutcome::AppliedChanged {
                content_version: 1,
                ..
            }
        ));
        publish_worker_open(&mut storage.lock().unwrap(), &nb, 11, true);
        assert!(matches!(
            publish(command(&nk, 18, "Newark catalog", 50)),
            PublishOutcome::AppliedChanged {
                content_version: 1,
                ..
            }
        ));
        publish_worker_open(&mut storage.lock().unwrap(), &nk, 51, true);
        let now = OffsetDateTime::from_unix_timestamp(1_784_289_602).unwrap();
        let policy = crate::FixedRefreshPolicyProvider::new(
            RefreshPolicy::try_new(StdDuration::from_secs(600), GeneralOpenInterval::public())
                .unwrap(),
        );
        let routes = crate::SharedProductRoutes::new_with_service_status(
            storage.clone(),
            SharedRuntimeContext::new(OpenCounterAudience::Public, move || now, policy),
            Arc::new(OpenRuntimeSnapshotRegistry::default()),
            Arc::new(crate::ServiceStatusRegistry::new(ServiceRuntimeV1::Public)),
        );
        let registry = routes.prepared_serving_registry();
        let old = registry.snapshot().unwrap();
        let worker = PreparedServingRebuildRuntime::spawn_with_clock(
            storage.clone(),
            policy,
            OpenCounterAudience::Public,
            routes.open_runtime(),
            registry.clone(),
            move || now,
        );
        let demand = worker.demand();
        let ticket = demand.begin_target_publication(nb.clone()).unwrap();
        first.observation_id = trace(20);
        assert!(matches!(
            publish(first),
            PublishOutcome::AppliedUnchanged {
                content_version: 1,
                ..
            }
        ));
        ticket.commit();
        let reissued = registry
            .snapshot_within(StdDuration::from_secs(120))
            .unwrap();
        let before = &old.foundation.catalogs[&nb];
        let after = &reissued.foundation.catalogs[&nb];
        assert_eq!(after.catalog.provenance.observation_id, trace(20));
        assert_eq!(before.catalog_json_bytes, after.catalog_json_bytes);
        assert!(Arc::ptr_eq(&before.dictionary, &after.dictionary));
        assert!(Arc::ptr_eq(&old.foundation.fts, &reissued.foundation.fts));
        let check_route = || {
            use crate::{ExtensionRequest, RequestMethod, RouteExtension};
            let request = bcsp_contracts::FilterOptionsRequestV2 {
                contract_version: bcsp_contracts::QUERY_CONTRACT_VERSION,
                term: nb.term().clone(),
                campuses: vec![nb.campus().clone()],
                field: FilterOptionsFieldV2::CourseLevel,
                query: None,
                limit: None,
            };
            assert_eq!(
                routes
                    .handle(ExtensionRequest::new(
                        RequestMethod::Post,
                        crate::PRODUCT_FILTER_OPTIONS_PATH,
                        None,
                        serde_json::to_vec(&bcsp_contracts::HttpRequestEnvelope::new(request))
                            .unwrap()
                    ))
                    .status(),
                200
            );
        };
        check_route();
        let second = command(&nb, 62, "Replacement catalog", 30);
        let ticket = demand.begin_target_publication(nb.clone()).unwrap();
        assert!(matches!(
            publish(second),
            PublishOutcome::AppliedChanged {
                content_version: 2,
                ..
            }
        ));
        publish_worker_open(&mut storage.lock().unwrap(), &nb, 31, true);
        ticket.commit();
        let upgraded = registry
            .snapshot_within(StdDuration::from_secs(120))
            .unwrap();
        let catalog = &upgraded.foundation.catalogs[&nb].catalog;
        assert_eq!(catalog.content_version.get(), 2);
        assert_eq!(catalog.provenance.observation_id, trace(30));
        assert!(catalog.course_variants.iter().any(|v| v.title
            == bcsp_contracts::CatalogFieldKnowledge::present("Replacement catalog".to_owned())));
        check_route();
        let snapshots = [
            old.snapshot.as_ref(),
            reissued.snapshot.as_ref(),
            upgraded.snapshot.as_ref(),
        ];
        let shared = &old.foundation.catalogs[&nk];
        for snapshot in snapshots {
            let bytes = snapshot.foundation.resident_estimated_bytes;
            assert!(bytes > 260 * MIB && bytes <= 512 * MIB, "{bytes}");
            assert!(Arc::ptr_eq(
                &shared.catalog,
                &snapshot.foundation.catalogs[&nk].catalog
            ));
        }
        let peak = live_resident_peak(snapshots.into_iter());
        let total: u64 = snapshots.iter().map(|s| s.resident_estimated_bytes).sum();
        // NK's Catalog is shared by all three generations. The two distinct
        // FTS indexes can add one extra page cache to the live estimate.
        let shared_catalog_bytes = 4 * shared.catalog_json_bytes;
        assert!(peak >= 810 * MIB);
        assert!(peak <= total - 2 * shared_catalog_bytes + PREPARED_SQLITE_CACHE_BYTE_BUDGET);
        assert!(PREPARED_RESIDENT_HIGH_WATERMARK.load(Ordering::Relaxed) >= peak);
        eprintln!(
            "large Catalog foundation bytes: v1={}, republication={}, v2={}, deduplicated peak={peak}",
            old.foundation.resident_estimated_bytes,
            reissued.foundation.resident_estimated_bytes,
            upgraded.foundation.resident_estimated_bytes
        );
        worker.shutdown().await;
    }

    #[test]
    fn resident_budget_rejects_an_oversized_generation() {
        assert!(ensure_prepared_resident_budget(PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET).is_ok());
        assert!(matches!(
            ensure_prepared_resident_budget(PREPARED_FOUNDATION_RESIDENT_BYTE_BUDGET + 1),
            Err(PreparedServingError::ResidentBudgetExceeded { .. })
        ));
    }
}
