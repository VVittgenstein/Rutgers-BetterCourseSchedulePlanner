use std::collections::BTreeMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use bcsp_catalog::{ProjectionError, to_catalog_discovery_response_v1};
use bcsp_contracts::{
    CatalogDiscoveryResponseV1, FilterSchemaV1, LiveOpenEvidenceV1, LiveOpenStateV1,
    MatchReasonCode, OpenCircuitState, OpenCircuitStatusV1, OpenSchedulerLane,
    OpenSchedulerStatusV1, OpenState, TermCampusKey, filter_schema_v1,
};
use bcsp_open::{
    GeneralOpenInterval, OpenCounterAudience, OpenProjectionError, OpenProjectionRuntime,
    OpenRefreshIntervals, ProjectedOpenStatusV1, WatchOpenInterval, project_open_status,
};
use bcsp_operational_storage::{OperationalStorage, StorageError};
use bcsp_query::OpenEvidence;
use thiserror::Error;
use time::OffsetDateTime;

use crate::SharedQueryError;

/// The refresh values consumed by shared Catalog/Open services.
///
/// Target adapters remain responsible for validating their own configuration
/// surface and converting it into this target-neutral type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RefreshPolicy {
    catalog_interval: Duration,
    open_intervals: OpenRefreshIntervals,
}

impl RefreshPolicy {
    pub fn try_new(
        catalog_interval: Duration,
        open_general_interval: GeneralOpenInterval,
    ) -> Result<Self, RefreshPolicyError> {
        let watch = match open_general_interval.mode() {
            bcsp_open::OpenRuntimeMode::Local => WatchOpenInterval::local_default(),
            bcsp_open::OpenRuntimeMode::Public => WatchOpenInterval::public(),
        };
        Self::try_new_with_intervals(
            catalog_interval,
            OpenRefreshIntervals::new(open_general_interval, watch),
        )
    }

    pub fn try_new_with_intervals(
        catalog_interval: Duration,
        open_intervals: OpenRefreshIntervals,
    ) -> Result<Self, RefreshPolicyError> {
        if catalog_interval.is_zero() {
            return Err(RefreshPolicyError::ZeroCatalogInterval);
        }
        Ok(Self {
            catalog_interval,
            open_intervals,
        })
    }

    pub const fn catalog_interval(self) -> Duration {
        self.catalog_interval
    }

    pub const fn open_general_interval(self) -> GeneralOpenInterval {
        self.open_intervals.general()
    }

    pub const fn open_intervals(self) -> OpenRefreshIntervals {
        self.open_intervals
    }

    pub fn effective_open_interval(self, has_active_watch: bool) -> Duration {
        self.open_intervals.effective(has_active_watch)
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum RefreshPolicyError {
    #[error("Catalog refresh interval must be positive")]
    ZeroCatalogInterval,
}

/// Dynamic policy seam. An entrypoint can expose its current policy for every
/// projection without teaching the shared services how that policy is stored.
pub trait RefreshPolicyProvider: Send + Sync {
    fn refresh_policy(&self) -> Result<RefreshPolicy, RefreshPolicyReadError>;
}

impl<F> RefreshPolicyProvider for F
where
    F: Fn() -> Result<RefreshPolicy, RefreshPolicyReadError> + Send + Sync,
{
    fn refresh_policy(&self) -> Result<RefreshPolicy, RefreshPolicyReadError> {
        self()
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("refresh policy is unavailable")]
pub struct RefreshPolicyReadError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FixedRefreshPolicyProvider(RefreshPolicy);

impl FixedRefreshPolicyProvider {
    pub const fn new(policy: RefreshPolicy) -> Self {
        Self(policy)
    }
}

impl RefreshPolicyProvider for FixedRefreshPolicyProvider {
    fn refresh_policy(&self) -> Result<RefreshPolicy, RefreshPolicyReadError> {
        Ok(self.0)
    }
}

pub trait ApplicationClock: Send + Sync {
    fn now(&self) -> OffsetDateTime;
}

impl<F> ApplicationClock for F
where
    F: Fn() -> OffsetDateTime + Send + Sync,
{
    fn now(&self) -> OffsetDateTime {
        self()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemApplicationClock;

impl ApplicationClock for SystemApplicationClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

/// Ephemeral scheduler/circuit facts for one Open target. These are never
/// reconstructed as active work after restart. Durable attempts, LKG state,
/// and counters continue to come from [`OperationalStorage`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenRuntimeSnapshot {
    pub lane: OpenSchedulerLane,
    pub active_watch_count: u64,
    pub next_due_at: Option<OffsetDateTime>,
    pub in_flight: bool,
    pub scheduler_lag_milliseconds: u64,
    pub actual_start_to_start_interval_milliseconds: Option<u64>,
    pub failure_streak: u32,
    pub circuit: OpenCircuitStatusV1,
}

impl Default for OpenRuntimeSnapshot {
    fn default() -> Self {
        Self {
            lane: OpenSchedulerLane::General,
            active_watch_count: 0,
            next_due_at: None,
            in_flight: false,
            scheduler_lag_milliseconds: 0,
            actual_start_to_start_interval_milliseconds: None,
            failure_streak: 0,
            circuit: OpenCircuitStatusV1 {
                state: OpenCircuitState::Closed,
                reason: None,
                opened_at: None,
                retry_at: None,
                diagnostic_recheck_required: false,
            },
        }
    }
}

/// Thread-safe ephemeral scheduler/circuit state keyed by Open target.
///
/// Missing targets deliberately project the neutral runtime snapshot. Durable
/// Open observations and counters remain in [`OperationalStorage`].
#[derive(Debug, Default)]
pub struct OpenRuntimeSnapshotRegistry {
    snapshots: RwLock<BTreeMap<TermCampusKey, OpenRuntimeSnapshot>>,
}

impl OpenRuntimeSnapshotRegistry {
    pub fn snapshot(
        &self,
        target: &TermCampusKey,
    ) -> Result<OpenRuntimeSnapshot, OpenRuntimeSnapshotRegistryError> {
        self.snapshots
            .read()
            .map_err(|_| OpenRuntimeSnapshotRegistryError)?
            .get(target)
            .cloned()
            .map_or_else(|| Ok(OpenRuntimeSnapshot::default()), Ok)
    }

    pub fn snapshots(
        &self,
        targets: &[TermCampusKey],
    ) -> Result<BTreeMap<TermCampusKey, OpenRuntimeSnapshot>, OpenRuntimeSnapshotRegistryError>
    {
        let snapshots = self
            .snapshots
            .read()
            .map_err(|_| OpenRuntimeSnapshotRegistryError)?;
        Ok(targets
            .iter()
            .cloned()
            .map(|target| {
                let snapshot = snapshots.get(&target).cloned().unwrap_or_default();
                (target, snapshot)
            })
            .collect())
    }

    pub fn replace(
        &self,
        target: TermCampusKey,
        snapshot: OpenRuntimeSnapshot,
    ) -> Result<Option<OpenRuntimeSnapshot>, OpenRuntimeSnapshotRegistryError> {
        self.snapshots
            .write()
            .map_err(|_| OpenRuntimeSnapshotRegistryError)
            .map(|mut snapshots| snapshots.insert(target, snapshot))
    }

    pub fn remove(
        &self,
        target: &TermCampusKey,
    ) -> Result<Option<OpenRuntimeSnapshot>, OpenRuntimeSnapshotRegistryError> {
        self.snapshots
            .write()
            .map_err(|_| OpenRuntimeSnapshotRegistryError)
            .map(|mut snapshots| snapshots.remove(target))
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("Open runtime snapshot registry is unavailable")]
pub struct OpenRuntimeSnapshotRegistryError;

/// Small target-neutral composition for both product entrypoints. The caller
/// explicitly selects the counter audience while storage ownership,
/// scheduling, HTTP hosting, and upstream transport remain in their existing
/// owners.
#[derive(Clone)]
pub struct SharedRuntimeContext<C, P> {
    counter_audience: OpenCounterAudience,
    clock: C,
    policy: P,
}

impl<C, P> SharedRuntimeContext<C, P>
where
    C: ApplicationClock,
    P: RefreshPolicyProvider,
{
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    pub fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    pub const fn new(counter_audience: OpenCounterAudience, clock: C, policy: P) -> Self {
        Self {
            counter_audience,
            clock,
            policy,
        }
    }

    pub const fn counter_audience(&self) -> OpenCounterAudience {
        self.counter_audience
    }

    /// The provider this context reads its policy from, so a host can hand
    /// the SAME reader to its refresh side instead of building a second one.
    pub const fn refresh_policy_provider(&self) -> &P {
        &self.policy
    }

    pub fn refresh_policy(&self) -> Result<RefreshPolicy, SharedRuntimeError> {
        self.policy
            .refresh_policy()
            .map_err(|_| SharedRuntimeError::RefreshPolicyUnavailable)
    }

    pub fn projection_runtime(
        &self,
        snapshot: &OpenRuntimeSnapshot,
    ) -> Result<OpenProjectionRuntime, SharedRuntimeError> {
        let now = self.clock.now();
        let policy = self.refresh_policy()?;
        Ok(self.projection_runtime_at(now, policy, snapshot))
    }

    pub fn open_status(
        &self,
        storage: &mut OperationalStorage,
        target: &TermCampusKey,
        snapshot: &OpenRuntimeSnapshot,
    ) -> Result<ProjectedOpenStatusV1, SharedRuntimeError> {
        let policy = self.refresh_policy()?;
        self.open_status_with_policy(storage, target, snapshot, policy)
    }

    pub(crate) fn open_status_with_policy(
        &self,
        storage: &mut OperationalStorage,
        target: &TermCampusKey,
        snapshot: &OpenRuntimeSnapshot,
        policy: RefreshPolicy,
    ) -> Result<ProjectedOpenStatusV1, SharedRuntimeError> {
        let runtime = self.projection_runtime_at(self.clock.now(), policy, snapshot);
        let started = Instant::now();
        let projected = project_open_status(storage, target, &runtime);
        tracing::debug!(
            target: "bcsp_performance",
            phase = "open_status_projection",
            elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            target_key = ?target,
        );
        projected.map_err(|source| SharedRuntimeError::OpenProjection {
            target: target.clone(),
            source,
        })
    }

    pub fn filter_schema(&self) -> FilterSchemaV1 {
        filter_schema_v1()
    }

    pub(crate) fn catalog_discovery_selector_at(
        &self,
        storage: &mut OperationalStorage,
        observed_at: OffsetDateTime,
    ) -> Result<CatalogDiscoveryResponseV1, SharedRuntimeError> {
        let discovery_load_started = Instant::now();
        let published = storage
            .published_discovery_snapshot()
            .map_err(SharedRuntimeError::CatalogDiscoveryStorage)?;
        tracing::debug!(
            target: "bcsp_performance",
            phase = "sqlite_discovery_snapshot_load",
            elapsed_us = u64::try_from(discovery_load_started.elapsed().as_micros())
                .unwrap_or(u64::MAX),
        );
        let selector_started = Instant::now();
        let selector = to_catalog_discovery_response_v1(&published, &[], observed_at)
            .map_err(SharedRuntimeError::CatalogDiscoveryProjection)?;
        tracing::debug!(
            target: "bcsp_performance",
            phase = "discovery_selector_projection",
            elapsed_us = u64::try_from(selector_started.elapsed().as_micros())
                .unwrap_or(u64::MAX),
            targets = selector.targets.len(),
        );
        Ok(selector)
    }

    fn projection_runtime_at(
        &self,
        now: OffsetDateTime,
        policy: RefreshPolicy,
        snapshot: &OpenRuntimeSnapshot,
    ) -> OpenProjectionRuntime {
        let general = policy.open_general_interval();
        let has_active_watch = snapshot.active_watch_count > 0;
        OpenProjectionRuntime {
            now,
            audience: self.counter_audience,
            scheduler: OpenSchedulerStatusV1 {
                lane: snapshot.lane,
                requested_general_interval_seconds: general.seconds(),
                requested_effective_interval_seconds: general.effective_seconds(has_active_watch),
                active_watch_count: snapshot.active_watch_count,
                next_due_at: snapshot.next_due_at,
                in_flight: snapshot.in_flight,
                scheduler_lag_milliseconds: snapshot.scheduler_lag_milliseconds,
                actual_start_to_start_interval_milliseconds: snapshot
                    .actual_start_to_start_interval_milliseconds,
                failure_streak: snapshot.failure_streak,
            },
            circuit: snapshot.circuit.clone(),
        }
    }
}

pub(crate) fn open_evidence(status: bcsp_contracts::OpenSectionStatusV1) -> OpenEvidence {
    let state = match status.state {
        OpenState::Open => LiveOpenStateV1::Open,
        OpenState::Closed => LiveOpenStateV1::Closed,
        OpenState::Unknown => LiveOpenStateV1::Unknown,
    };
    OpenEvidence {
        section_key: status.section_key,
        evidence: LiveOpenEvidenceV1 {
            state,
            observed_at: status.freshness.observed_at,
            fresh_until: status.freshness.fresh_until,
            uncertainty: status
                .freshness
                .uncertainty
                .map(|_| MatchReasonCode::SourceUnavailable),
        },
    }
}

#[derive(Debug, Error)]
pub enum SharedRuntimeError {
    #[error("refresh policy could not be read")]
    RefreshPolicyUnavailable,
    #[error("Open status projection failed for target {target:?}")]
    OpenProjection {
        target: TermCampusKey,
        #[source]
        source: OpenProjectionError,
    },
    #[error("Catalog discovery storage read failed")]
    CatalogDiscoveryStorage(#[source] StorageError),
    #[error("Catalog discovery projection failed")]
    CatalogDiscoveryProjection(#[source] ProjectionError),
    #[error(transparent)]
    Query(#[from] SharedQueryError),
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU16, Ordering};

    use bcsp_contracts::TraceId;
    use bcsp_open::GeneralOpenInterval;

    use super::*;

    fn run_id() -> TraceId {
        TraceId::from_str("00000000-0000-4000-8000-000000000010").expect("valid run ID")
    }

    fn policy(open_seconds: u32) -> RefreshPolicy {
        RefreshPolicy::try_new(
            Duration::from_secs(600),
            GeneralOpenInterval::local(open_seconds).expect("valid local interval"),
        )
        .expect("valid policy")
    }

    #[test]
    fn active_watch_uses_the_shared_minimum_policy_without_clamping_three_seconds() {
        let fast = policy(3);
        let normal = policy(30);
        assert_eq!(fast.effective_open_interval(false), Duration::from_secs(3));
        assert_eq!(fast.effective_open_interval(true), Duration::from_secs(3));
        assert_eq!(
            normal.effective_open_interval(false),
            Duration::from_secs(30)
        );
        assert_eq!(
            normal.effective_open_interval(true),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn runtime_projection_binds_injected_counter_scope_clock_and_live_policy() {
        let current_seconds = Arc::new(AtomicU16::new(30));
        let provider_seconds = Arc::clone(&current_seconds);
        let provider = move || Ok(policy(u32::from(provider_seconds.load(Ordering::SeqCst))));
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("valid time");
        let context = SharedRuntimeContext::new(
            OpenCounterAudience::Local { run_id: run_id() },
            move || now,
            provider,
        );
        let snapshot = OpenRuntimeSnapshot {
            lane: OpenSchedulerLane::ActiveWatch,
            active_watch_count: 2,
            ..OpenRuntimeSnapshot::default()
        };

        let first = context
            .projection_runtime(&snapshot)
            .expect("first projection");
        assert_eq!(first.now, now);
        assert_eq!(
            first.audience,
            OpenCounterAudience::Local { run_id: run_id() }
        );
        assert_eq!(first.scheduler.requested_general_interval_seconds, 30);
        assert_eq!(first.scheduler.requested_effective_interval_seconds, 10);
        assert_eq!(first.scheduler.active_watch_count, 2);

        current_seconds.store(3, Ordering::SeqCst);
        let after_setting_change = context
            .projection_runtime(&snapshot)
            .expect("updated projection");
        assert_eq!(
            after_setting_change
                .scheduler
                .requested_general_interval_seconds,
            3
        );
        assert_eq!(
            after_setting_change
                .scheduler
                .requested_effective_interval_seconds,
            3
        );

        let public = SharedRuntimeContext::new(
            OpenCounterAudience::Public,
            move || now,
            FixedRefreshPolicyProvider::new(policy(30)),
        )
        .projection_runtime(&OpenRuntimeSnapshot::default())
        .expect("public projection");
        assert_eq!(public.audience, OpenCounterAudience::Public);
        assert_eq!(public.scheduler.requested_general_interval_seconds, 30);
        assert_eq!(public.scheduler.requested_effective_interval_seconds, 30);
    }

    #[test]
    fn invalid_catalog_interval_and_unavailable_settings_fail_closed() {
        assert_eq!(
            RefreshPolicy::try_new(
                Duration::ZERO,
                GeneralOpenInterval::local(30).expect("valid Open interval")
            ),
            Err(RefreshPolicyError::ZeroCatalogInterval)
        );
        let context =
            SharedRuntimeContext::new(OpenCounterAudience::Public, OffsetDateTime::now_utc, || {
                Err(RefreshPolicyReadError)
            });
        assert!(matches!(
            context.projection_runtime(&OpenRuntimeSnapshot::default()),
            Err(SharedRuntimeError::RefreshPolicyUnavailable)
        ));
    }
}
