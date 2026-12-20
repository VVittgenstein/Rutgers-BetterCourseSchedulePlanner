use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bcsp_application::{
    ActiveReadStamp, FilterScopeCheck, PREPARED_REQUEST_ADMISSION_WAIT, PreparedServingError,
    PreparedServingRegistry, ServiceStatusRegistry, SessionNonce, SharedWatchSocket,
    TargetRefreshDemand, check_filter_scopes, is_product_campus, product_target_keys,
    product_term_publication,
};
use bcsp_contracts::{
    ContractDecodeError, FilterFieldId, FilterRequestV1, HttpRequestEnvelope, HttpSuccessEnvelope,
    InvalidDynamicFilterValueV3, NormalizedFilterValuesV1, SectionKey, ServiceTermPublicationV2,
    ServiceWorkStateV2, SystemTraceIdSource, TermId, TraceId, TraceIdSource,
    decode_versioned_envelope_json,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_local_user_state::{
    CurrentFiltersRevision, HistoryFilter, LocalSettings, PageRequest, PersonalStateError,
    PersonalStateStore, SavedViewContent, SavedViewDefinition, SavedViewMatch, SavedViewReviewCode,
    SavedViewReviewReason, SavedViewRevision, SettingsRevision, StoredCurrentFilters, UnixMillis,
    UserStateRevision, WalCheckpointMode,
};
use bcsp_operational_storage::{CatalogRead, StorageError};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use time::OffsetDateTime;

use crate::{
    DesiredWatchBatchMutationV1, DesiredWatchCoordinator, DesiredWatchCoordinatorError,
    DesiredWatchMutationV1, LOCAL_DESIRED_WATCH_CONTRACT_VERSION, LocalApiErrorCode,
    LocalPrimaryDatabase, LocalSurfaceFailure, LocalSurfaceOutcome, LocalSurfaceState,
};

const LOCAL_USER_DATA_RESET_TOKEN_TTL: Duration = Duration::from_secs(60);

struct PendingLocalUserDataReset {
    token: TraceId,
    expected_state_revision: UserStateRevision,
    expires_at: Instant,
}

#[cfg(test)]
#[derive(Clone, Copy, Eq, PartialEq)]
enum ReadCheckpoint {
    CatalogPinned,
    ApplyPrechecked,
}

#[cfg(test)]
type ReadHook = Box<dyn Fn(&PersonalSurface, ReadCheckpoint) + Send + Sync>;

pub struct PersonalSurface {
    clock: fn() -> OffsetDateTime,
    database: Arc<Mutex<LocalPrimaryDatabase>>,
    mutation_store: Arc<Mutex<PersonalStateStore>>,
    watch: Arc<SharedWatchSocket>,
    pending_reset: Mutex<Option<PendingLocalUserDataReset>>,
    target_refresh_demand: TargetRefreshDemand,
    service_status: Option<Arc<ServiceStatusRegistry>>,
    prepared_serving: Arc<PreparedServingRegistry>,
    prepared_admission_wait: Duration,
    desired_watch: Option<Arc<DesiredWatchCoordinator>>,
    #[cfg(test)]
    read_hook: Option<ReadHook>,
}

impl PersonalSurface {
    pub fn new(
        database: Arc<Mutex<LocalPrimaryDatabase>>,
        mutation_store: PersonalStateStore,
        watch: Arc<SharedWatchSocket>,
        prepared_serving: Arc<PreparedServingRegistry>,
    ) -> Self {
        Self {
            clock: OffsetDateTime::now_utc,
            database,
            mutation_store: Arc::new(Mutex::new(mutation_store)),
            watch,
            pending_reset: Mutex::new(None),
            target_refresh_demand: TargetRefreshDemand::default(),
            service_status: None,
            prepared_serving,
            prepared_admission_wait: PREPARED_REQUEST_ADMISSION_WAIT,
            desired_watch: None,
            #[cfg(test)]
            read_hook: None,
        }
    }

    pub(crate) fn with_clock(mut self, clock: fn() -> OffsetDateTime) -> Self {
        self.clock = clock;
        self
    }

    /// Replaces how long a personal read waits for a committed prepared
    /// publication barrier to clear before answering 503 `STORAGE_BUSY`.
    #[must_use]
    pub const fn with_prepared_admission_wait(mut self, admission_wait: Duration) -> Self {
        self.prepared_admission_wait = admission_wait;
        self
    }

    /// The mutation connection, shared so the runtime can report its
    /// transaction state in the WAL starvation diagnostic.
    pub fn mutation_store_handle(&self) -> Arc<Mutex<PersonalStateStore>> {
        Arc::clone(&self.mutation_store)
    }

    /// Attaches the desired-watch coordinator.
    ///
    /// Optional so isolated fixtures can build a surface without one; the
    /// production composition always supplies it, and without it the two
    /// desired-watch routes report the local build is not configured for
    /// them rather than inventing an empty authority.
    pub fn with_desired_watch(mut self, coordinator: Arc<DesiredWatchCoordinator>) -> Self {
        self.desired_watch = Some(coordinator);
        self
    }

    pub fn with_target_refresh_demand(
        mut self,
        target_refresh_demand: TargetRefreshDemand,
    ) -> Self {
        self.target_refresh_demand = target_refresh_demand;
        self
    }

    pub fn with_service_status(mut self, service_status: Arc<ServiceStatusRegistry>) -> Self {
        self.service_status = Some(service_status);
        self
    }

    fn coordinator(&self) -> Result<&DesiredWatchCoordinator, LocalSurfaceFailure> {
        self.desired_watch
            .as_deref()
            .ok_or_else(|| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))
    }

    #[cfg(test)]
    fn observe_read(&self, point: ReadCheckpoint) {
        if let Some(hook) = &self.read_hook {
            hook(self, point);
        }
    }

    /// Wait for active admission before taking the primary mutex. Read the personal records
    /// again if the pinned operational transaction observes a different publication.
    fn read_with_validation<T>(
        &self,
        load: impl Fn(&PersonalStateStore) -> Result<T, PersonalStateError>,
        queue: impl Fn(&T) -> Result<Vec<&NormalizedFilterValuesV1>, LocalSurfaceFailure>,
    ) -> Result<(T, Vec<FilterScopeCheck>), LocalSurfaceFailure> {
        let started = Instant::now();
        let mut first_attempt = true;
        loop {
            let now = (self.clock)();
            let window = RutgersTermWindow::at(now, RutgersTermWindowScope::Local);
            let remaining = if first_attempt {
                self.prepared_admission_wait
            } else {
                self.prepared_admission_wait
                    .saturating_sub(started.elapsed())
            };
            let final_retry = !first_attempt && remaining.is_zero();
            first_attempt = false;
            let admission = match window {
                Ok(window) => self
                    .prepared_serving
                    .active_read_within(window.current_term(), remaining)
                    .map(|stamp| Some((window, stamp))),
                Err(_) => self
                    .prepared_serving
                    .global_active_read_within(remaining)
                    .map(|()| None),
            }
            .map_err(|error| {
                if final_retry
                    && !self.prepared_admission_wait.is_zero()
                    && matches!(error, PreparedServingError::SnapshotRebuilding)
                {
                    self.prepared_serving.record_active_read_timeout(started);
                }
                map_prepared_error(error)
            })?;
            let mut database = self.lock_database()?;
            let records = database
                .personal()
                .consistent_read(&load)
                .map_err(map_personal_error)?;
            let filters = queue(&records)?;
            let Some((_, stamp)) = admission.filter(|(window, _)| {
                filters.iter().any(|filter| {
                    window
                        .visible_terms()
                        .iter()
                        .any(|term| term.term() == filter.term())
                })
            }) else {
                drop(database);
                let checks = vec![FilterScopeCheck::TermUnavailable; filters.len()];
                return Ok((records, checks));
            };
            let validate = |read: &CatalogRead<'_>| {
                #[cfg(test)]
                self.observe_read(ReadCheckpoint::CatalogPinned);
                if !self.prepared_serving.active_read_matches(&stamp)? {
                    return Ok(ValidationStep::StampMismatch);
                }
                check_filter_scopes_fail_closed(
                    &self.prepared_serving,
                    &stamp,
                    now,
                    &filters,
                    |batch| check_filter_scopes(read, &stamp, now, batch),
                )
            };
            let result = match database
                .operational_mut()
                .open_prepared_snapshot_reader()
                .map_err(map_reader_open_error)?
            {
                Some(mut reader) => {
                    drop(database);
                    let result = reader.with_catalog_read(validate);
                    drop(reader);
                    result
                }
                None => {
                    let result = database.operational_mut().with_catalog_read(validate);
                    drop(database);
                    result
                }
            };
            let step = match result {
                Err(error) if error.is_source_integrity_failure() => {
                    ValidationStep::Validated(window_fallback_checks(now, &filters))
                }
                result => result.map_err(map_prepared_error)?,
            };
            match step {
                ValidationStep::Validated(checks) => return Ok((records, checks)),
                ValidationStep::StampMismatch if final_retry => {
                    if !self.prepared_admission_wait.is_zero() {
                        self.prepared_serving.record_active_read_timeout(started);
                    }
                    return Err(LocalSurfaceFailure::service_unavailable(
                        LocalApiErrorCode::StorageBusy,
                    ));
                }
                ValidationStep::StampMismatch => continue,
            }
        }
    }

    fn with_store<T>(
        &self,
        operation: impl FnOnce(&PersonalStateStore) -> Result<T, PersonalStateError>,
    ) -> Result<T, LocalSurfaceFailure> {
        let database = self.lock_database()?;
        operation(database.personal()).map_err(map_personal_error)
    }

    fn lock_database(&self) -> Result<MutexGuard<'_, LocalPrimaryDatabase>, LocalSurfaceFailure> {
        self.database
            .lock()
            .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))
    }

    fn with_mutation_store<T>(
        &self,
        operation: impl FnOnce(&mut PersonalStateStore) -> Result<T, PersonalStateError>,
    ) -> Result<T, LocalSurfaceFailure> {
        let mut store = self.lock_mutation_store()?;
        operation(&mut store).map_err(map_personal_error)
    }

    fn lock_mutation_store(
        &self,
    ) -> Result<MutexGuard<'_, PersonalStateStore>, LocalSurfaceFailure> {
        self.mutation_store
            .lock()
            .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))
    }
}

impl PersonalSurface {
    /// One desired-watch compare-and-swap, followed immediately by a
    /// reconcile, so the response describes what is actually running rather
    /// than what was asked for.
    fn write_desired(
        &self,
        body: &[u8],
        original_revisions: bool,
    ) -> Result<LocalSurfaceOutcome, LocalSurfaceFailure> {
        let mutation: DesiredWatchMutationV1 = decode_payload(body)?;
        if mutation.contract_version != LOCAL_DESIRED_WATCH_CONTRACT_VERSION {
            return Err(LocalSurfaceFailure::bad_request(
                LocalApiErrorCode::UnsupportedProtocolVersion,
            ));
        }
        let result = self
            .coordinator()?
            .submit_with_revisions(&mutation, original_revisions)
            .map_err(map_coordinator_error)?;
        Ok(LocalSurfaceOutcome {
            status: result.outcome.http_status(),
            body: encode_watch_result(&result, original_revisions)?,
        })
    }

    fn write_desired_batch(
        &self,
        body: &[u8],
        original_revisions: bool,
    ) -> Result<LocalSurfaceOutcome, LocalSurfaceFailure> {
        let mutation: DesiredWatchBatchMutationV1 = decode_payload(body)?;
        if mutation.contract_version != LOCAL_DESIRED_WATCH_CONTRACT_VERSION {
            return Err(LocalSurfaceFailure::bad_request(
                LocalApiErrorCode::UnsupportedProtocolVersion,
            ));
        }
        let result = self
            .coordinator()?
            .submit_batch_with_revisions(&mutation, original_revisions)
            .map_err(map_coordinator_error)?;
        Ok(LocalSurfaceOutcome {
            status: result.outcome.http_status(),
            body: encode_watch_result(&result, original_revisions)?,
        })
    }
}

impl LocalSurfaceState for PersonalSurface {
    fn bootstrap(&self, nonce: &SessionNonce) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Bootstrap<'a, T> {
            mode: &'static str,
            session_nonce: &'a str,
            state: T,
        }

        let ((mut state, current_raw, raw_snapshots), checks) = self.read_with_validation(
            |store| {
                let state = store.snapshot_in_read(PageRequest::DEFAULT)?;
                let current_raw = store.current_filters_raw_snapshot()?;
                let raw_snapshots = load_saved_view_raw_snapshots(store, &state.saved_views)?;
                Ok((state, current_raw, raw_snapshots))
            },
            |(state, raw, snapshots)| {
                Ok(queued_filters(
                    &state.current_filters,
                    raw.as_ref(),
                    &state.saved_views,
                    snapshots,
                ))
            },
        )?;
        project_compatibility(
            &mut state.current_filters,
            current_raw.as_ref(),
            &mut state.saved_views,
            &raw_snapshots,
            checks,
        );

        state.active_watch_count = u8::try_from(self.watch.total_active_watch_count())
            .unwrap_or(crate::LOCAL_MAX_ACTIVE_WATCHES);
        encode(&Bootstrap {
            mode: "LOCAL",
            session_nonce: nonce.as_str(),
            state,
        })
    }

    /// The desired-watch authority read.
    ///
    /// One response, one snapshot, every row: the 255 sections a user may
    /// desire plus the full removal history is 767 rows, and the whole point
    /// of a tombstone is that a page can tell "removed at revision N" from
    /// "never existed". Paginating would hand a page a partial view it could
    /// not distinguish from the complete one, so the response is bounded by
    /// proof instead -- see `LOCAL_DESIRED_WATCH_RESPONSE_BUDGET_BYTES`.
    fn desired_watch(&self) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let state = self.coordinator()?.read().map_err(map_coordinator_error)?;
        encode(&state)
    }

    fn put_desired_watch(&self, body: &[u8]) -> Result<LocalSurfaceOutcome, LocalSurfaceFailure> {
        self.write_desired(body, false)
    }

    fn put_desired_watch_batch(
        &self,
        body: &[u8],
    ) -> Result<LocalSurfaceOutcome, LocalSurfaceFailure> {
        self.write_desired_batch(body, false)
    }

    fn put_desired_watch_original(
        &self,
        body: &[u8],
        batch: bool,
    ) -> Result<LocalSurfaceOutcome, LocalSurfaceFailure> {
        if batch {
            self.write_desired_batch(body, true)
        } else {
            self.write_desired(body, true)
        }
    }

    fn settings(&self) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let settings = self.with_store(|store| store.settings())?;
        encode(&settings)
    }

    fn put_settings(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Update {
            expected_user_state_revision: UserStateRevision,
            expected_revision: u64,
            value: LocalSettings,
        }

        let update: Update = decode_payload(body)?;
        let revision =
            SettingsRevision::try_from(update.expected_revision).map_err(map_personal_error)?;
        let stored = self.with_mutation_store(|store| {
            store.compare_and_swap_settings(
                update.expected_user_state_revision,
                revision,
                &update.value,
            )
        })?;
        encode(&stored)
    }

    fn pull_term(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Request {
            contract_version: u16,
            term: TermId,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        enum Disposition {
            Enqueued,
            AlreadyRequested,
            AlreadyReady,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Response {
            contract_version: u16,
            term: TermId,
            disposition: Disposition,
            target_count: u64,
        }

        let request: Request = decode_payload(body)?;
        if request.contract_version != 1 {
            return Err(LocalSurfaceFailure::bad_request(
                LocalApiErrorCode::UnsupportedProtocolVersion,
            ));
        }
        let now = (self.clock)();
        let window = RutgersTermWindow::at(now, RutgersTermWindowScope::Local)
            .map_err(|_| LocalSurfaceFailure::unprocessable(LocalApiErrorCode::TermOutOfRange))?;
        let visible = window
            .visible_terms()
            .iter()
            .find(|term| term.term() == &request.term)
            .filter(|term| !term.auto_managed())
            .ok_or_else(|| LocalSurfaceFailure::unprocessable(LocalApiErrorCode::TermOutOfRange))?;
        let mut database = self.lock_database()?;
        let published = database
            .operational_mut()
            .published_discovery_snapshot()
            .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))?;
        if product_term_publication(&published, visible.term(), now)
            != ServiceTermPublicationV2::Published
        {
            return Err(LocalSurfaceFailure::unprocessable(
                LocalApiErrorCode::TermNotPublished,
            ));
        }
        let targets = product_target_keys(visible.term());
        let missing_targets = targets
            .iter()
            .filter(|target| {
                !database
                    .operational_mut()
                    .complete_target_snapshot_state(target)
                    .is_ok_and(|state| state.ready)
            })
            .cloned()
            .collect::<Vec<_>>();
        drop(database);
        let active_targets = self
            .service_status
            .as_ref()
            .map(|status| {
                status
                    .snapshot()
                    .map(|snapshot| {
                        snapshot
                            .target_activities
                            .into_iter()
                            .filter(|activity| {
                                matches!(
                                    activity.work_state,
                                    ServiceWorkStateV2::Queued | ServiceWorkStateV2::Running
                                ) || (activity.work_state == ServiceWorkStateV2::RetryWait
                                    && activity.next_retry_at.is_some())
                            })
                            .map(|activity| activity.target)
                            .collect::<std::collections::BTreeSet<_>>()
                    })
                    .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))
            })
            .transpose()?
            .unwrap_or_default();
        let pullable_targets = missing_targets
            .iter()
            .filter(|target| !active_targets.contains(*target))
            .cloned()
            .collect::<Vec<_>>();
        let disposition = if missing_targets.is_empty() {
            Disposition::AlreadyReady
        } else {
            let term_enqueued = self
                .target_refresh_demand
                .request_manual_term(request.term.clone())
                .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))?;
            let target_retries = self
                .target_refresh_demand
                .request_manual_target_retries(&pullable_targets)
                .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))?;
            if term_enqueued || target_retries > 0 {
                Disposition::Enqueued
            } else {
                Disposition::AlreadyRequested
            }
        };
        encode(&Response {
            contract_version: 1,
            term: request.term,
            disposition,
            target_count: pullable_targets.len() as u64,
        })
    }

    fn selection(&self) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let selection = self.with_store(|store| store.selected_sections())?;
        encode(&selection)
    }

    fn put_selection(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Update {
            expected_user_state_revision: UserStateRevision,
            sections: Vec<SectionKey>,
        }

        let update: Update = decode_payload(body)?;
        let existing = self.with_store(|store| store.selected_sections())?;
        let existing = existing
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let window = RutgersTermWindow::at((self.clock)(), RutgersTermWindowScope::Local)
            .map_err(|_| LocalSurfaceFailure::unprocessable(LocalApiErrorCode::TermOutOfRange))?;
        if update.sections.iter().any(|section| {
            !existing.contains(section) && !is_product_campus(section.campus().as_str())
        }) {
            return Err(LocalSurfaceFailure::unprocessable(
                LocalApiErrorCode::InvalidLocalState,
            ));
        }
        if update.sections.iter().any(|section| {
            !existing.contains(section)
                && !window
                    .visible_terms()
                    .iter()
                    .any(|term| term.watchable() && term.term() == section.term())
        }) {
            return Err(LocalSurfaceFailure::unprocessable(
                LocalApiErrorCode::TermOutOfRange,
            ));
        }
        self.with_mutation_store(|store| {
            store.replace_selected_sections(update.expected_user_state_revision, &update.sections)
        })?;
        encode(&update.sections)
    }

    fn history(&self) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let history = self.with_store(|store| {
            store.consistent_read(|store| {
                store.episode_history(&HistoryFilter::default(), PageRequest::DEFAULT)
            })
        })?;
        encode(&history)
    }

    fn current_filters(&self) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let ((mut current, raw), checks) = self.read_with_validation(
            |store| {
                Ok((
                    store.current_filters()?,
                    store.current_filters_raw_snapshot()?,
                ))
            },
            |(current, raw)| Ok(queued_filters(current, raw.as_ref(), &[], &[])),
        )?;
        project_compatibility(&mut current, raw.as_ref(), &mut [], &[], checks);
        encode(&current)
    }

    fn put_current_filters(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Update {
            expected_user_state_revision: UserStateRevision,
            expected_current_filters_revision: CurrentFiltersRevision,
            filters: FilterRequestV1,
        }

        let update: Update = decode_payload(body)?;
        let current = self.with_mutation_store(|store| {
            store.replace_current_filters(
                update.expected_user_state_revision,
                update.expected_current_filters_revision,
                &update.filters,
            )
        })?;
        encode(&current)
    }

    fn saved_views(&self) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct SavedViewListItem {
            definition: SavedViewDefinition,
            match_state: SavedViewMatch,
        }

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct SavedViewLibrary {
            state_revision: UserStateRevision,
            current_filters: bcsp_local_user_state::StoredCurrentFilters,
            views: Vec<SavedViewListItem>,
        }

        let ((mut current_filters, current_raw, mut definitions, raw_snapshots), checks) = self
            .read_with_validation(
                |store| {
                    let current = store.current_filters()?;
                    let raw = store.current_filters_raw_snapshot()?;
                    let definitions = store.saved_views()?;
                    let snapshots = load_saved_view_raw_snapshots(store, &definitions)?;
                    Ok((current, raw, definitions, snapshots))
                },
                |(current, raw, definitions, snapshots)| {
                    Ok(queued_filters(
                        current,
                        raw.as_ref(),
                        definitions,
                        snapshots,
                    ))
                },
            )?;
        project_compatibility(
            &mut current_filters,
            current_raw.as_ref(),
            &mut definitions,
            &raw_snapshots,
            checks,
        );
        let views = definitions
            .into_iter()
            .map(|definition| SavedViewListItem {
                match_state: definition.match_current(&current_filters),
                definition,
            })
            .collect();
        let library = SavedViewLibrary {
            state_revision: current_filters.state_revision,
            current_filters,
            views,
        };
        encode(&library)
    }

    fn create_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Create {
            expected_user_state_revision: UserStateRevision,
            expected_current_filters_revision: CurrentFiltersRevision,
            name: String,
            filters: FilterRequestV1,
        }

        let create: Create = decode_payload(body)?;
        let now = unix_millis_now()?;
        let mutation = self.with_mutation_store(|store| {
            store.create_saved_view(
                create.expected_user_state_revision,
                create.expected_current_filters_revision,
                &create.name,
                &create.filters,
                now,
            )
        })?;
        encode(&mutation)
    }

    fn apply_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let command: SavedViewCommand = decode_payload(body)?;
        let (precheck, checks) = self.read_with_validation(
            |store| command.precheck_apply(store),
            |precheck| match precheck {
                ApplyPrecheck::Conflict(_) => Ok(Vec::new()),
                ApplyPrecheck::Validate(view, raw_revision) => {
                    Ok(vec![applicable_filters(view, *raw_revision)?.values()])
                }
            },
        )?;
        #[cfg(test)]
        self.observe_read(ReadCheckpoint::ApplyPrechecked);
        if let ApplyPrecheck::Conflict(failure) = precheck {
            return Err(failure);
        }
        if !matches!(checks.as_slice(), [FilterScopeCheck::Values(values)] if values.is_empty()) {
            return Err(LocalSurfaceFailure::unprocessable(
                LocalApiErrorCode::SavedViewIncompatible,
            ));
        }
        let current = self.with_mutation_store(|store| {
            store.apply_saved_view(
                command.expected_user_state_revision,
                command.expected_current_filters_revision,
                command.id,
                command.expected_view_revision,
            )
        })?;
        encode(&current)
    }

    fn rename_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Rename {
            expected_user_state_revision: UserStateRevision,
            expected_current_filters_revision: CurrentFiltersRevision,
            id: TraceId,
            expected_view_revision: SavedViewRevision,
            name: String,
        }

        let rename: Rename = decode_payload(body)?;
        let now = unix_millis_now()?;
        let mutation = self.with_mutation_store(|store| {
            store.rename_saved_view(
                rename.expected_user_state_revision,
                rename.expected_current_filters_revision,
                rename.id,
                rename.expected_view_revision,
                &rename.name,
                now,
            )
        })?;
        encode(&mutation)
    }

    fn update_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Update {
            expected_user_state_revision: UserStateRevision,
            expected_current_filters_revision: CurrentFiltersRevision,
            id: TraceId,
            expected_view_revision: SavedViewRevision,
            filters: FilterRequestV1,
        }

        let update: Update = decode_payload(body)?;
        let now = unix_millis_now()?;
        let mutation = self.with_mutation_store(|store| {
            store.update_saved_view(
                update.expected_user_state_revision,
                update.expected_current_filters_revision,
                update.id,
                update.expected_view_revision,
                &update.filters,
                now,
            )
        })?;
        encode(&mutation)
    }

    fn duplicate_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Duplicate {
            expected_user_state_revision: UserStateRevision,
            id: TraceId,
            expected_view_revision: SavedViewRevision,
            name: String,
        }

        let duplicate: Duplicate = decode_payload(body)?;
        let now = unix_millis_now()?;
        let mutation = self.with_mutation_store(|store| {
            store.duplicate_saved_view(
                duplicate.expected_user_state_revision,
                duplicate.id,
                duplicate.expected_view_revision,
                &duplicate.name,
                now,
            )
        })?;
        encode(&mutation)
    }

    fn delete_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let command: SavedViewCommand = decode_payload(body)?;
        let result = self.with_mutation_store(|store| {
            store.delete_saved_view(
                command.expected_user_state_revision,
                command.expected_current_filters_revision,
                command.id,
                command.expected_view_revision,
            )
        })?;
        encode(&result)
    }

    fn delete_all_saved_views(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let command: CurrentFiltersCommand = decode_payload(body)?;
        let result = self.with_mutation_store(|store| {
            store.delete_all_saved_views(
                command.expected_user_state_revision,
                command.expected_current_filters_revision,
            )
        })?;
        encode(&result)
    }

    fn reset_current_filters(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        let command: CurrentFiltersCommand = decode_payload(body)?;
        let current = self.with_mutation_store(|store| {
            store.reset_current_filters(
                command.expected_user_state_revision,
                command.expected_current_filters_revision,
                None,
            )
        })?;
        encode(&current)
    }

    fn prepare_local_user_data_reset(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Prepare {
            expected_user_state_revision: UserStateRevision,
        }

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Prepared {
            confirmation_token: TraceId,
            expected_user_state_revision: UserStateRevision,
            expires_in_seconds: u64,
        }

        let prepare: Prepare = decode_payload(body)?;
        let mutation_store = self.lock_mutation_store()?;
        let current = mutation_store
            .user_state_revision()
            .map_err(map_personal_error)?;
        if current != prepare.expected_user_state_revision {
            return Err(LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::UserStateRevisionConflict,
                current.get(),
            ));
        }
        let mut ids = SystemTraceIdSource;
        let token = ids.next_trace_id();
        let mut pending_reset = self
            .pending_reset
            .lock()
            .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))?;
        *pending_reset = Some(PendingLocalUserDataReset {
            token,
            expected_state_revision: current,
            expires_at: Instant::now() + LOCAL_USER_DATA_RESET_TOKEN_TTL,
        });
        drop(pending_reset);
        drop(mutation_store);
        encode(&Prepared {
            confirmation_token: token,
            expected_user_state_revision: current,
            expires_in_seconds: LOCAL_USER_DATA_RESET_TOKEN_TTL.as_secs(),
        })
    }

    fn confirm_local_user_data_reset(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Confirm {
            confirmation_token: TraceId,
        }

        let confirm: Confirm = decode_payload(body)?;
        let mut mutation_store = self.lock_mutation_store()?;
        let expected_state_revision = {
            let mut pending_reset = self
                .pending_reset
                .lock()
                .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))?;
            consume_reset_confirmation(
                &mut pending_reset,
                confirm.confirmation_token,
                Instant::now(),
            )?
        };

        // The reset is ONE lifecycle barrier over two owners, not two
        // independent clean-ups. Between stopping the watches and clearing
        // the rows, a page can attach and a reconcile can read rows that are
        // about to be deleted -- and arm them. The barrier is what makes that
        // impossible: nothing materializes from the moment it is raised, and
        // it is not lowered until every physical watch the process holds has
        // been stopped by identity and every record forgotten.
        let coordinator = self.desired_watch.as_deref();
        if let Some(coordinator) = coordinator {
            coordinator
                .begin_authority_reset()
                .map_err(map_coordinator_error)?;
        }
        self.watch.stop();
        self.watch.flush_dispatch_sink();
        let reset = mutation_store.clear_personal_data(expected_state_revision);
        // Attempted on BOTH paths. A reset that could not clear the database
        // must not leave the process holding watches whose records it has
        // forgotten, and must not leave materialization frozen for the rest
        // of the process's life either.
        let finished = match coordinator {
            Some(coordinator) => coordinator.finish_authority_reset(),
            None => Ok(()),
        };
        // The storage answer comes first: a clear that was refused is the
        // more specific thing to tell the user, and the barrier stays raised
        // for the teardown either way.
        let reset = reset.map_err(map_personal_error)?;
        // And an unfinished teardown is never reported as a completed reset.
        // The rows are gone but the watches are not: the process is still
        // polling Rutgers for sections the user just deleted, with nothing
        // left on any page to stop them by. Saying "done" here is the exact
        // shape of lie this surface exists to refuse -- so the caller is told
        // to try again, and `tick` keeps finishing the job underneath.
        finished.map_err(map_coordinator_error)?;
        encode(&reset)
    }

    fn checkpoint_wal(&self) -> Result<(), LocalSurfaceFailure> {
        self.with_mutation_store(|store| store.checkpoint_wal(WalCheckpointMode::Truncate))
            .map(|_| ())
    }
}

fn load_saved_view_raw_snapshots(
    store: &PersonalStateStore,
    definitions: &[SavedViewDefinition],
) -> Result<Vec<ViewRawSnapshot>, PersonalStateError> {
    let mut snapshots = Vec::with_capacity(definitions.len());
    for definition in definitions {
        if definition.schema_version > 2 || definition.content.filters().is_none() {
            continue;
        }
        if let Some((revision, raw)) = store.saved_view_raw_snapshot(definition.id)? {
            snapshots.push((definition.id, revision, raw));
        }
    }
    Ok(snapshots)
}

enum ValidationStep {
    StampMismatch,
    Validated(Vec<FilterScopeCheck>),
}

fn map_reader_open_error(error: StorageError) -> LocalSurfaceFailure {
    // The primary connection has already verified FTS5. A failed probe on the new
    // read connection can indicate contention while creating its temporary table.
    match error {
        StorageError::Fts5Unavailable => {
            LocalSurfaceFailure::service_unavailable(LocalApiErrorCode::StorageBusy)
        }
        error => map_prepared_error(error.into()),
    }
}

fn map_prepared_error(error: PreparedServingError) -> LocalSurfaceFailure {
    if matches!(error, PreparedServingError::SnapshotRebuilding) || error.is_storage_busy() {
        LocalSurfaceFailure::service_unavailable(LocalApiErrorCode::StorageBusy)
    } else {
        LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError)
    }
}

fn window_fallback_checks(
    now: OffsetDateTime,
    filters: &[&NormalizedFilterValuesV1],
) -> Vec<FilterScopeCheck> {
    let Ok(window) = RutgersTermWindow::at(now, RutgersTermWindowScope::Local) else {
        return vec![FilterScopeCheck::TermUnavailable; filters.len()];
    };
    let visible: BTreeSet<_> = window
        .visible_terms()
        .iter()
        .map(|term| term.term())
        .collect();
    filters
        .iter()
        .map(|filter| {
            if visible.contains(filter.term()) {
                FilterScopeCheck::CampusUnavailable
            } else {
                FilterScopeCheck::TermUnavailable
            }
        })
        .collect()
}

/// Catalog fact tables and keyword probes used by this filter's value checks.
fn filter_dependency_mask(filter: &NormalizedFilterValuesV1) -> u8 {
    let variant = !filter.subjects().is_empty()
        || !filter.course_number_bands().is_empty()
        || !filter.levels().is_empty()
        || !filter.core().codes.is_empty();
    let section = !filter.instructors().is_empty() || !filter.exam_codes().is_empty();
    let occurrence = !filter.meeting_locations().locations.is_empty();
    let keyword = filter.keywords().is_some();
    u8::from(variant)
        | (u8::from(section) << 1)
        | (u8::from(occurrence) << 2)
        | (u8::from(keyword) << 3)
}

fn check_filter_scopes_fail_closed(
    registry: &PreparedServingRegistry,
    stamp: &ActiveReadStamp,
    now: OffsetDateTime,
    filters: &[&NormalizedFilterValuesV1],
    mut check: impl FnMut(
        &[&NormalizedFilterValuesV1],
    ) -> Result<Vec<FilterScopeCheck>, PreparedServingError>,
) -> Result<ValidationStep, PreparedServingError> {
    let retry = |error: PreparedServingError| match error {
        PreparedServingError::PublicationChanged => Ok(!registry.active_read_matches(stamp)?),
        error if error.is_source_integrity_failure() => Ok(false),
        error => Err(error),
    };
    let error = match check(filters) {
        Ok(checks) => return Ok(ValidationStep::Validated(checks)),
        Err(error) => error,
    };
    if retry(error)? {
        return Ok(ValidationStep::StampMismatch);
    }

    let mut checks = window_fallback_checks(now, filters);
    if filters.len() == 1 {
        return Ok(ValidationStep::Validated(checks));
    }
    let mut groups = BTreeMap::new();
    for (index, filter) in filters.iter().enumerate() {
        let keywords: BTreeSet<_> = filter
            .keywords()
            .into_iter()
            .flat_map(|keywords| keywords.tokens())
            .map(|token| token.to_ascii_lowercase())
            .collect();
        groups
            .entry((
                filter.term(),
                filter.campuses(),
                filter_dependency_mask(filter),
                keywords,
            ))
            .or_insert_with(Vec::new)
            .push(index);
    }
    // A single scope already has its answer from the full batch.
    if groups.len() > 1 {
        for indices in groups.into_values() {
            let group: Vec<_> = indices.iter().map(|&index| filters[index]).collect();
            match check(&group) {
                Ok(results) => {
                    for (index, check) in indices.into_iter().zip(results) {
                        checks[index] = check;
                    }
                }
                Err(error) => {
                    if retry(error)? {
                        return Ok(ValidationStep::StampMismatch);
                    }
                }
            }
        }
    }
    Ok(ValidationStep::Validated(checks))
}

type CurrentRawSnapshot = (CurrentFiltersRevision, u64, JsonValue);
type ViewRawSnapshot = (TraceId, SavedViewRevision, JsonValue);

enum CompatibilityReview<'a> {
    Unchanged,
    MissingRaw,
    Check(&'a FilterRequestV1, Option<&'a JsonValue>),
}

impl<'a> CompatibilityReview<'a> {
    fn filters(self) -> Option<&'a NormalizedFilterValuesV1> {
        match self {
            Self::Check(filters, _) => Some(filters.values()),
            _ => None,
        }
    }

    fn replacement(
        self,
        checks: &mut impl Iterator<Item = FilterScopeCheck>,
    ) -> Option<SavedViewContent> {
        let (raw, reasons) = match self {
            Self::Unchanged => return None,
            Self::MissingRaw => (
                None,
                vec![scope_unavailable_reason(FilterFieldId::CourseTerm)],
            ),
            Self::Check(_, raw) => {
                let check = checks.next().expect("one result for each queued filter");
                (raw, scope_review_reasons(check))
            }
        };
        (!reasons.is_empty()).then(|| SavedViewContent::ReviewRequired {
            raw_snapshot: raw.cloned().unwrap_or(JsonValue::Null),
            reasons,
        })
    }
}

fn scope_review_reasons(check: FilterScopeCheck) -> Vec<SavedViewReviewReason> {
    match check {
        FilterScopeCheck::TermUnavailable => {
            vec![scope_unavailable_reason(FilterFieldId::CourseTerm)]
        }
        FilterScopeCheck::CampusUnavailable => {
            vec![scope_unavailable_reason(FilterFieldId::CourseCampus)]
        }
        FilterScopeCheck::Values(invalid) => dynamic_value_review_reasons(invalid),
    }
}

fn current_review<'a>(
    current: &'a StoredCurrentFilters,
    raw: Option<&'a CurrentRawSnapshot>,
) -> CompatibilityReview<'a> {
    let Some(filters) = current
        .value
        .as_ref()
        .and_then(|value| value.content.filters())
    else {
        return CompatibilityReview::Unchanged;
    };
    match raw {
        Some((_, version, _)) if *version > 2 => CompatibilityReview::Unchanged,
        Some((revision, _, raw)) if *revision == current.revision => {
            CompatibilityReview::Check(filters, Some(raw))
        }
        _ => CompatibilityReview::MissingRaw,
    }
}

fn view_review<'a>(
    view: &'a SavedViewDefinition,
    snapshots: &'a [ViewRawSnapshot],
) -> CompatibilityReview<'a> {
    let Some(filters) = view.content.filters() else {
        return CompatibilityReview::Unchanged;
    };
    let raw = snapshots
        .iter()
        .find(|(id, revision, _)| *id == view.id && *revision == view.revision)
        .map(|(_, _, raw)| raw);
    if raw.is_none() && view.schema_version <= 2 {
        CompatibilityReview::MissingRaw
    } else {
        CompatibilityReview::Check(filters, raw)
    }
}

fn queued_filters<'a>(
    current: &'a StoredCurrentFilters,
    raw: Option<&'a CurrentRawSnapshot>,
    views: &'a [SavedViewDefinition],
    snapshots: &'a [ViewRawSnapshot],
) -> Vec<&'a NormalizedFilterValuesV1> {
    std::iter::once(current_review(current, raw))
        .chain(views.iter().map(|view| view_review(view, snapshots)))
        .filter_map(CompatibilityReview::filters)
        .collect()
}

fn project_compatibility(
    current: &mut StoredCurrentFilters,
    raw: Option<&CurrentRawSnapshot>,
    views: &mut [SavedViewDefinition],
    snapshots: &[ViewRawSnapshot],
    checks: Vec<FilterScopeCheck>,
) {
    let mut checks = checks.into_iter();
    if let Some(content) = current_review(current, raw).replacement(&mut checks)
        && let Some(value) = &mut current.value
    {
        value.content = content;
    }
    for view in views {
        if let Some(content) = view_review(view, snapshots).replacement(&mut checks) {
            view.content = content;
        }
    }
    debug_assert!(checks.next().is_none());
}

fn applicable_filters(
    definition: &SavedViewDefinition,
    raw_revision: Option<SavedViewRevision>,
) -> Result<&FilterRequestV1, LocalSurfaceFailure> {
    definition
        .content
        .filters()
        .filter(|_| definition.schema_version > 2 || raw_revision == Some(definition.revision))
        .ok_or_else(|| LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible))
}

fn dynamic_value_review_reasons(
    invalid_values: impl IntoIterator<Item = InvalidDynamicFilterValueV3>,
) -> Vec<SavedViewReviewReason> {
    invalid_values
        .into_iter()
        .map(|invalid| invalid.field)
        .collect::<std::collections::BTreeSet<FilterFieldId>>()
        .into_iter()
        .map(|field| SavedViewReviewReason {
            stable_id: field.wire_name().to_owned(),
            code: SavedViewReviewCode::DynamicValueUnavailable,
        })
        .collect()
}

fn scope_unavailable_reason(field: FilterFieldId) -> SavedViewReviewReason {
    SavedViewReviewReason {
        stable_id: field.wire_name().to_owned(),
        code: SavedViewReviewCode::ScopeUnavailable,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CurrentFiltersCommand {
    expected_user_state_revision: UserStateRevision,
    expected_current_filters_revision: CurrentFiltersRevision,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedViewCommand {
    expected_user_state_revision: UserStateRevision,
    expected_current_filters_revision: CurrentFiltersRevision,
    id: TraceId,
    expected_view_revision: SavedViewRevision,
}

enum ApplyPrecheck {
    Conflict(LocalSurfaceFailure),
    Validate(SavedViewDefinition, Option<SavedViewRevision>),
}

impl SavedViewCommand {
    fn precheck_apply(
        &self,
        store: &PersonalStateStore,
    ) -> Result<ApplyPrecheck, PersonalStateError> {
        let state = store.user_state_revision()?;
        if state != self.expected_user_state_revision {
            return Ok(ApplyPrecheck::Conflict(
                LocalSurfaceFailure::revision_conflict(
                    LocalApiErrorCode::UserStateRevisionConflict,
                    state.get(),
                ),
            ));
        }
        let current = store.current_filters()?.revision;
        if current != self.expected_current_filters_revision {
            return Ok(ApplyPrecheck::Conflict(
                LocalSurfaceFailure::revision_conflict(
                    LocalApiErrorCode::CurrentFiltersRevisionConflict,
                    current.get(),
                ),
            ));
        }
        let Some(view) = store.saved_view(self.id)? else {
            return Ok(ApplyPrecheck::Conflict(LocalSurfaceFailure::not_found(
                LocalApiErrorCode::SavedViewNotFound,
            )));
        };
        if view.revision != self.expected_view_revision {
            return Ok(ApplyPrecheck::Conflict(
                LocalSurfaceFailure::revision_conflict(
                    LocalApiErrorCode::SavedViewRevisionConflict,
                    view.revision.get(),
                ),
            ));
        }
        let raw_revision = store
            .saved_view_raw_snapshot(self.id)?
            .map(|(revision, _)| revision);
        Ok(ApplyPrecheck::Validate(view, raw_revision))
    }
}

fn unix_millis_now() -> Result<UnixMillis, LocalSurfaceFailure> {
    let milliseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))?
        .as_millis();
    let milliseconds = i64::try_from(milliseconds)
        .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))?;
    UnixMillis::try_from(milliseconds)
        .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))
}

fn consume_reset_confirmation(
    pending: &mut Option<PendingLocalUserDataReset>,
    provided_token: TraceId,
    now: Instant,
) -> Result<UserStateRevision, LocalSurfaceFailure> {
    let Some(candidate) = pending.take() else {
        return Err(LocalSurfaceFailure::conflict(
            LocalApiErrorCode::ResetConfirmationRequired,
        ));
    };
    if now >= candidate.expires_at {
        return Err(LocalSurfaceFailure::conflict(
            LocalApiErrorCode::ResetConfirmationExpired,
        ));
    }
    if provided_token != candidate.token {
        *pending = Some(candidate);
        return Err(LocalSurfaceFailure::conflict(
            LocalApiErrorCode::ResetConfirmationInvalid,
        ));
    }
    Ok(candidate.expected_state_revision)
}

fn decode_payload<T>(body: &[u8]) -> Result<T, LocalSurfaceFailure>
where
    T: for<'de> Deserialize<'de>,
{
    decode_versioned_envelope_json::<HttpRequestEnvelope<T>>(body)
        .map(HttpRequestEnvelope::into_payload)
        .map_err(|error| match error {
            ContractDecodeError::UnsupportedProtocolVersion { .. } => {
                LocalSurfaceFailure::bad_request(LocalApiErrorCode::UnsupportedProtocolVersion)
            }
            ContractDecodeError::MalformedRequest => {
                LocalSurfaceFailure::bad_request(LocalApiErrorCode::MalformedRequest)
            }
        })
}

fn encode_watch_result<T: Serialize>(
    result: &T,
    original: bool,
) -> Result<Vec<u8>, LocalSurfaceFailure> {
    if !original {
        return encode(result);
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Receipt<T> {
        #[serde(flatten)]
        envelope: HttpSuccessEnvelope<T>,
        original_commit_revisions: bool,
    }
    serde_json::to_vec(&Receipt {
        envelope: HttpSuccessEnvelope::new(result),
        original_commit_revisions: true,
    })
    .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))
}

fn encode<T>(value: &T) -> Result<Vec<u8>, LocalSurfaceFailure>
where
    T: Serialize,
{
    serde_json::to_vec(&HttpSuccessEnvelope::new(value))
        .map_err(|_| LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError))
}

/// Maps a coordinator failure onto a status.
///
/// A busy database is 503 and not 500: nothing is broken, another writer
/// simply holds it, and the same request succeeds on retry. Reporting it as
/// an internal error would tell a page to give up on a command that is still
/// perfectly submittable -- and, worse, would look identical to a real fault.
fn map_coordinator_error(error: DesiredWatchCoordinatorError) -> LocalSurfaceFailure {
    match error {
        DesiredWatchCoordinatorError::Storage(error) => map_personal_error(error),
        DesiredWatchCoordinatorError::Poisoned => {
            LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError)
        }
        DesiredWatchCoordinatorError::InvalidBatch => {
            LocalSurfaceFailure::bad_request(LocalApiErrorCode::MalformedRequest)
        }
        // Retryable, and deliberately not an internal error: nothing is
        // broken, the process is still trying, and the honest instruction to
        // the caller is to ask again rather than to assume either outcome.
        DesiredWatchCoordinatorError::ResetIncomplete => {
            LocalSurfaceFailure::service_unavailable(LocalApiErrorCode::ResetIncomplete)
        }
    }
}

fn map_personal_error(error: PersonalStateError) -> LocalSurfaceFailure {
    match error {
        PersonalStateError::RevisionConflict { actual, .. } => {
            LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::SettingsRevisionConflict,
                actual,
            )
        }
        PersonalStateError::UserStateRevisionConflict { actual, .. } => {
            LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::UserStateRevisionConflict,
                actual,
            )
        }
        PersonalStateError::CurrentFiltersRevisionConflict { actual, .. } => {
            LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::CurrentFiltersRevisionConflict,
                actual,
            )
        }
        PersonalStateError::SavedViewRevisionConflict { actual, .. } => {
            LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::SavedViewRevisionConflict,
                actual,
            )
        }
        PersonalStateError::SavedViewNameConflict {
            existing_revision, ..
        } => LocalSurfaceFailure::revision_conflict(
            LocalApiErrorCode::SavedViewNameConflict,
            existing_revision,
        ),
        PersonalStateError::SavedViewNotFound { .. } => {
            LocalSurfaceFailure::not_found(LocalApiErrorCode::SavedViewNotFound)
        }
        PersonalStateError::SavedViewIncompatible { .. } => {
            LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible)
        }
        PersonalStateError::InvalidSavedViewName | PersonalStateError::InvalidFilterSnapshot => {
            LocalSurfaceFailure::bad_request(LocalApiErrorCode::InvalidSavedView)
        }
        PersonalStateError::StorageFull => {
            LocalSurfaceFailure::insufficient_storage(LocalApiErrorCode::StorageFull)
        }
        PersonalStateError::InvalidSetting(_)
        | PersonalStateError::DuplicateSelection(_)
        | PersonalStateError::SelectionLimitExceeded { .. }
        | PersonalStateError::InvalidDesiredWatchBatch
        | PersonalStateError::InvalidPageLimit
        | PersonalStateError::InvalidPageOffset
        | PersonalStateError::InvalidEpisodeSummary => {
            LocalSurfaceFailure::bad_request(LocalApiErrorCode::InvalidLocalState)
        }
        error if error.is_storage_busy() => {
            LocalSurfaceFailure::service_unavailable(LocalApiErrorCode::StorageBusy)
        }
        _ => LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError),
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, path::PathBuf, str::FromStr};

    use crate::{LocalRuntimePaths, OperationalGate};
    use bcsp_application::{
        FixedRefreshPolicyProvider, NoopWatchDispatchSink, OpenRuntimeSnapshotRegistry,
        RefreshPolicy, SharedRuntimeContext, build_prepared_serving_snapshot,
    };
    use bcsp_catalog::{
        normalize_target, to_catalog_refresh_command, to_discovery_refresh_command,
    };
    use bcsp_contracts::{ServiceRuntimeV1, TermCampusKey};
    use bcsp_open::{GeneralOpenInterval, OpenCounterAudience};
    use bcsp_operational_storage::{
        BeginOpenPullAttemptCommand, EmptySnapshotDecision, FinishOpenPullSuccessCommand,
        OpenHttpAuditMetadata, OpenRequestLane, OperationalStorage,
    };
    use bcsp_rutgers_client::{
        DiscoverySnapshot, DiscoverySourceInput, SourceProvenance, decode_catalog_payload,
        decode_discovery_payload,
    };
    use bcsp_watch::WatchStartAdmission;
    use rusqlite::Connection;

    use bcsp_contracts::{
        CampusCode, FilterTokenV1, FilterValuesInputV1, NormalizedFilterValuesV1, TermId,
    };
    use serde_json::json;

    use super::*;

    fn trace(value: u64) -> TraceId {
        TraceId::from_str(&format!("00000000-0000-4000-8000-{value:012x}")).unwrap()
    }

    #[test]
    fn expired_reset_confirmation_is_consumed_and_rejected() {
        let token = trace(1);
        let mut pending = Some(PendingLocalUserDataReset {
            token,
            expected_state_revision: UserStateRevision::try_from(7).unwrap(),
            expires_at: Instant::now() - Duration::from_millis(1),
        });
        assert_eq!(
            consume_reset_confirmation(&mut pending, token, Instant::now()),
            Err(LocalSurfaceFailure::conflict(
                LocalApiErrorCode::ResetConfirmationExpired
            ))
        );
        assert!(pending.is_none());
    }

    #[test]
    fn wrong_reset_token_does_not_consume_the_real_single_use_token() {
        let token = trace(2);
        let expected = UserStateRevision::try_from(8).unwrap();
        let now = Instant::now();
        let mut pending = Some(PendingLocalUserDataReset {
            token,
            expected_state_revision: expected,
            expires_at: now + Duration::from_secs(1),
        });
        assert_eq!(
            consume_reset_confirmation(&mut pending, trace(3), now),
            Err(LocalSurfaceFailure::conflict(
                LocalApiErrorCode::ResetConfirmationInvalid
            ))
        );
        assert_eq!(
            consume_reset_confirmation(&mut pending, token, now),
            Ok(expected)
        );
        assert!(pending.is_none());
    }

    #[test]
    fn invalid_legacy_dynamic_options_project_every_reason_with_the_original_snapshot() {
        let id = trace(4);
        let revision = SavedViewRevision::try_from(3).unwrap();
        let mut input =
            FilterValuesInputV1::for_term(TermId::try_from("92026").expect("synthetic term"));
        input.campuses = vec![CampusCode::try_from("NB").expect("synthetic campus")];
        input.instructors =
            vec![FilterTokenV1::try_from("Removed Instructor").expect("valid token")];
        let filters =
            FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).expect("valid filters"));
        let definition = SavedViewDefinition {
            id,
            name: "Legacy".to_owned(),
            schema_version: 1,
            revision,
            content: SavedViewContent::Compatible {
                filters: Box::new(filters),
            },
            created_at: UnixMillis::try_from(1).unwrap(),
            updated_at: UnixMillis::try_from(2).unwrap(),
        };
        let raw = json!({
            "codecVersion": 1,
            "schemaVersion": 1,
            "fields": {"FLT-S06": ["Removed Instructor"]},
        });
        let mut definitions = vec![definition.clone()];
        let mut current = StoredCurrentFilters {
            state_revision: UserStateRevision::try_from(1).unwrap(),
            revision: CurrentFiltersRevision::try_from(0).unwrap(),
            value: None,
        };
        let invalid = vec![
            InvalidDynamicFilterValueV3 {
                field: FilterFieldId::CourseSubject,
                value: "999".into(),
            },
            InvalidDynamicFilterValueV3 {
                field: FilterFieldId::SectionInstructor,
                value: "Removed Instructor".into(),
            },
        ];
        project_compatibility(
            &mut current,
            None,
            &mut definitions,
            &[(id, revision, raw.clone())],
            vec![FilterScopeCheck::Values(invalid)],
        );
        assert_eq!(
            definitions[0].content,
            SavedViewContent::ReviewRequired {
                raw_snapshot: raw,
                reasons: vec![
                    SavedViewReviewReason {
                        stable_id: "FLT-C03".to_owned(),
                        code: SavedViewReviewCode::DynamicValueUnavailable,
                    },
                    SavedViewReviewReason {
                        stable_id: "FLT-S05".to_owned(),
                        code: SavedViewReviewCode::DynamicValueUnavailable,
                    },
                ],
            }
        );

        let mut raced = vec![definition.clone()];
        let wrong = [(
            id,
            SavedViewRevision::try_from(4).unwrap(),
            json!({"wrongRevision": true}),
        )];
        assert!(queued_filters(&current, None, &raced, &wrong).is_empty());
        project_compatibility(&mut current, None, &mut raced, &wrong, vec![]);
        assert_eq!(
            raced[0].content,
            SavedViewContent::ReviewRequired {
                raw_snapshot: JsonValue::Null,
                reasons: vec![scope_unavailable_reason(FilterFieldId::CourseTerm)],
            },
            "a raw snapshot from another revision is never attached and the view fails closed"
        );

        let mut missing = vec![definition];
        project_compatibility(&mut current, None, &mut missing, &[], vec![]);
        assert_eq!(
            missing[0].content,
            SavedViewContent::ReviewRequired {
                raw_snapshot: JsonValue::Null,
                reasons: vec![scope_unavailable_reason(FilterFieldId::CourseTerm)],
            },
            "a missing legacy raw snapshot cannot leave a temporarily compatible view",
        );
    }

    #[test]
    fn exact_validation_invalid_values_become_stably_sorted_unique_field_reasons() {
        let reasons = dynamic_value_review_reasons([
            InvalidDynamicFilterValueV3 {
                field: FilterFieldId::SectionInstructor,
                value: "Removed A".to_owned(),
            },
            InvalidDynamicFilterValueV3 {
                field: FilterFieldId::CourseSubject,
                value: "999".to_owned(),
            },
            InvalidDynamicFilterValueV3 {
                field: FilterFieldId::SectionInstructor,
                value: "Removed B".to_owned(),
            },
            InvalidDynamicFilterValueV3 {
                field: FilterFieldId::SectionExam,
                value: "X".to_owned(),
            },
        ]);
        assert_eq!(
            reasons,
            vec![
                SavedViewReviewReason {
                    stable_id: "FLT-C03".to_owned(),
                    code: SavedViewReviewCode::DynamicValueUnavailable,
                },
                SavedViewReviewReason {
                    stable_id: "FLT-S05".to_owned(),
                    code: SavedViewReviewCode::DynamicValueUnavailable,
                },
                SavedViewReviewReason {
                    stable_id: "FLT-S09".to_owned(),
                    code: SavedViewReviewCode::DynamicValueUnavailable,
                },
            ]
        );
    }

    #[test]
    fn missing_or_mismatched_legacy_raw_is_fail_closed_without_attaching_wrong_json() {
        let revision = SavedViewRevision::try_from(3).expect("view revision");
        let current_revision = CurrentFiltersRevision::try_from(4).expect("current revision");
        let filters = FilterRequestV1::new(
            NormalizedFilterValuesV1::try_new(FilterValuesInputV1::for_term(
                TermId::try_from("92026").expect("term"),
            ))
            .expect("filters"),
        );
        let definition = SavedViewDefinition {
            id: trace(9),
            name: "Missing raw".to_owned(),
            schema_version: 2,
            revision,
            content: SavedViewContent::Compatible {
                filters: Box::new(filters.clone()),
            },
            created_at: UnixMillis::try_from(1).unwrap(),
            updated_at: UnixMillis::try_from(2).unwrap(),
        };
        assert!(applicable_filters(&definition, None).is_err());
        assert!(
            applicable_filters(&definition, Some(SavedViewRevision::try_from(2).unwrap())).is_err()
        );
        assert_eq!(
            applicable_filters(&definition, Some(revision)).unwrap(),
            &filters
        );
        let mut current = bcsp_local_user_state::StoredCurrentFilters {
            state_revision: UserStateRevision::try_from(1).expect("state revision"),
            revision: current_revision,
            value: Some(bcsp_local_user_state::CurrentFilters {
                association: bcsp_local_user_state::FilterAssociation::Custom,
                content: SavedViewContent::Compatible {
                    filters: Box::new(filters),
                },
            }),
        };
        let other_revision = (
            CurrentFiltersRevision::try_from(3).unwrap(),
            2,
            json!("wrong"),
        );
        assert!(queued_filters(&current, Some(&other_revision), &[], &[]).is_empty());
        assert!(queued_filters(&current, None, &[], &[]).is_empty());
        project_compatibility(&mut current, None, &mut [], &[], vec![]);
        assert_eq!(
            current.value.expect("current value").content,
            SavedViewContent::ReviewRequired {
                raw_snapshot: JsonValue::Null,
                reasons: vec![scope_unavailable_reason(FilterFieldId::CourseTerm)],
            },
            "missing current-filter raw cannot remain auto-applicable",
        );
    }

    const ACTIVE: &str = "72026";
    const OTHER: &str = "92026";
    const START: &str = "2026-07-18T00:00:00Z";
    const END: &str = "2026-07-18T00:00:01Z";

    fn fixed_time() -> OffsetDateTime {
        time::macros::datetime!(2026-07-18 01:00 UTC)
    }

    fn publish_selector(db: &mut OperationalStorage, suffix: u64) {
        let body = serde_json::to_vec(&json!({
            "sourceVersion":"scope-v1",
            "terms":[{"termId":ACTIVE,"year":2026,"termCode":"7","display":"Summer","published":true},
                     {"termId":OTHER,"year":2026,"termCode":"9","display":"Fall","published":true}],
            "campuses":[{"campusCode":"NB","display":"New Brunswick","enabled":true}],
            "targets":[{"termId":ACTIVE,"campusCode":"NB","enabled":true},
                       {"termId":OTHER,"campusCode":"NB","enabled":true}],"subjects":[]
        })).unwrap();
        let selector = DiscoverySnapshot::try_from_bundle(vec![DiscoverySourceInput::selector(
            decode_discovery_payload(&body).unwrap(),
            SourceProvenance::from_body("SELECTOR", START, &body),
        )])
        .unwrap();
        db.apply_discovery_refresh(
            to_discovery_refresh_command(&selector, trace(suffix), START, END).unwrap(),
        )
        .unwrap();
    }

    fn publish_target(db: &mut OperationalStorage, term: &str, subject: &str, suffix: u64) {
        let target = TermCampusKey::try_new(term, "NB").unwrap();
        let body = serde_json::to_vec(&[json!({
            "campusCode":"NB","courseString":format!("01:{subject}:111"),"subject":subject,"courseNumber":"111",
            "title":"Topology","sections":[{"campusCode":"NB","index":"10001","number":"01","meetingTimes":[],"instructors":[]}]
        })]).unwrap();
        let catalog = normalize_target(
            target.clone(),
            decode_catalog_payload(&body).unwrap(),
            SourceProvenance::from_body("CATALOG", START, &body),
        )
        .unwrap();
        db.apply_catalog_refresh(
            to_catalog_refresh_command(&catalog, trace(suffix), START, END).unwrap(),
            EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty,
            bcsp_catalog::CATALOG_DERIVATION_VERSION,
        )
        .unwrap();
        let version = db
            .target_state(&target)
            .unwrap()
            .unwrap()
            .current_content_version;
        db.begin_open_pull_attempt(&BeginOpenPullAttemptCommand {
            target,
            attempt_id: trace(suffix + 1),
            run_id: trace(suffix + 2),
            captured_catalog_content_version: version,
            rutgers_day: "2026-07-17".into(),
            started_at: START.into(),
            lane: OpenRequestLane::ActiveWatch,
            requested_interval_seconds: Some(30),
            effective_interval_seconds: Some(10),
            schedule_lag_ms: Some(0),
        })
        .unwrap();
        db.finish_open_pull_success(FinishOpenPullSuccessCommand {
            attempt_id: trace(suffix + 1),
            completed_at: END.into(),
            open_sections: vec![SectionKey::try_new(term, "NB", "10001").unwrap()],
            source_value_count: 1,
            watched_sections: vec![],
            gate_hold: false,
            gate_catalog_set_identity: None,
            http: OpenHttpAuditMetadata {
                http_status: Some(200),
                decoded_bytes: Some(9),
                decoded_body_sha256: Some("a".repeat(64)),
                content_type: Some("application/json".into()),
                cache_status: Some(bcsp_operational_storage::OpenCacheStatus::Miss),
                ..Default::default()
            },
        })
        .unwrap();
    }

    fn snapshot(db: &mut OperationalStorage) -> bcsp_application::PreparedServingSnapshot {
        let policy =
            RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
                .unwrap();
        let runtime = SharedRuntimeContext::new(
            OpenCounterAudience::Local { run_id: trace(90) },
            fixed_time,
            FixedRefreshPolicyProvider::new(policy),
        );
        build_prepared_serving_snapshot(
            db,
            &runtime,
            &OpenRuntimeSnapshotRegistry::default(),
            ServiceRuntimeV1::Local,
        )
        .unwrap()
    }

    struct Fixture {
        surface: PersonalSurface,
        path: PathBuf,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new(memory: bool) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let executable = directory.path().join("fixture.exe");
            std::fs::write(&executable, []).unwrap();
            let paths = LocalRuntimePaths::from_executable(&executable).unwrap();
            let path = paths.database().to_owned();
            let gate = OperationalGate::open(paths).unwrap();
            let database = gate.database();
            let registry = Arc::new(PreparedServingRegistry::default());
            {
                let mut primary = database.lock().unwrap();
                let db = primary.operational_mut();
                if memory {
                    *db = OperationalStorage::open_in_memory().unwrap();
                }
                assert_eq!(
                    db.open_prepared_snapshot_reader().unwrap().is_none(),
                    memory
                );
                publish_selector(db, 1);
                publish_target(db, ACTIVE, "198", 10);
                registry.publish_if_unchanged(None, snapshot(db)).unwrap();
                publish_target(db, OTHER, "640", 20);
                assert!(
                    !registry
                        .snapshot()
                        .unwrap()
                        .is_ready(&TermCampusKey::try_new(OTHER, "NB").unwrap())
                );
            }
            let watch = SharedWatchSocket::try_new(
                Arc::new(|_: &SectionKey| WatchStartAdmission::admitted(None)),
                Arc::new(NoopWatchDispatchSink),
            )
            .unwrap();
            let surface = PersonalSurface::new(
                database,
                PersonalStateStore::open(&path).unwrap(),
                Arc::new(watch),
                registry,
            )
            .with_clock(fixed_time)
            .with_prepared_admission_wait(Duration::ZERO);
            Self {
                surface,
                path,
                _directory: directory,
            }
        }

        fn create_view(&self, name: &str, term: &str, subject: &str) -> SavedViewDefinition {
            let mut input = FilterValuesInputV1::for_term(TermId::try_from(term).unwrap());
            input.subjects = vec![subject.try_into().unwrap()];
            self.create_view_with_values(name, NormalizedFilterValuesV1::try_new(input).unwrap())
        }

        fn create_view_with_values(
            &self,
            name: &str,
            values: NormalizedFilterValuesV1,
        ) -> SavedViewDefinition {
            let filters = FilterRequestV1::new(values);
            self.surface
                .with_mutation_store(|store| {
                    let current = store.current_filters()?;
                    store.create_saved_view(
                        current.state_revision,
                        current.revision,
                        name,
                        &filters,
                        UnixMillis::try_from(1).unwrap(),
                    )
                })
                .unwrap()
                .definition
        }

        fn apply_body(&self, id: TraceId, revision: SavedViewRevision) -> Vec<u8> {
            let current = self.surface.with_store(|s| s.current_filters()).unwrap();
            serde_json::to_vec(&HttpRequestEnvelope::new(json!({
                "expectedUserStateRevision":current.state_revision,"expectedCurrentFiltersRevision":current.revision,
                "id":id,"expectedViewRevision":revision
            }))).unwrap()
        }

        fn legacy_current(&self, schema: i64, term: &str, subject: &str) -> JsonValue {
            let raw = json!({"codecVersion":1,"schemaVersion":schema,"fields":{"FLT-C01":term,"FLT-C03":[subject]}});
            Connection::open(&self.path).unwrap().execute(
                "UPDATE personal_current_filters_v1 SET schema_version = ?1, snapshot_json = ?2 WHERE singleton_id = 1",
                rusqlite::params![schema, raw.to_string()],
            ).unwrap();
            raw
        }

        fn checkpoint(&self) {
            // A frame written after the response detects a reader holding an older WAL end mark.
            Connection::open(&self.path)
                .unwrap()
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS checkpoint_probe(n INTEGER);
                 INSERT INTO checkpoint_probe VALUES (1);",
                )
                .unwrap();
            let check = self
                .surface
                .with_mutation_store(|s| s.checkpoint_wal(WalCheckpointMode::Passive))
                .unwrap();
            assert!(check.log_frames > 0);
            assert_eq!(
                (check.busy, check.checkpointed_frames),
                (0, check.log_frames)
            );
        }

        fn start_worker(&self) -> bcsp_application::PreparedServingRebuildRuntime {
            let policy =
                RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
                    .unwrap();
            bcsp_application::PreparedServingRebuildRuntime::spawn_with_clock(
                Arc::new(Mutex::new(OperationalStorage::open(&self.path).unwrap())),
                FixedRefreshPolicyProvider::new(policy),
                OpenCounterAudience::Local { run_id: trace(90) },
                Arc::new(OpenRuntimeSnapshotRegistry::default()),
                self.surface.prepared_serving.clone(),
                fixed_time,
            )
        }
    }

    fn data(bytes: Vec<u8>) -> JsonValue {
        serde_json::from_slice::<JsonValue>(&bytes).unwrap()["data"].take()
    }

    #[test]
    fn apply_preserves_the_observed_conflict_when_a_concurrent_writer_reaches_the_expected_revision()
     {
        let mut fixture = Fixture::new(false);
        let incompatible = fixture.create_view("Unavailable subject", OTHER, "999");
        fixture.create_view("Current", ACTIVE, "198");
        let current = fixture
            .surface
            .with_store(|store| store.current_filters())
            .unwrap();
        let expected_revision = current.revision.get() + 1;
        let command = serde_json::to_vec(&HttpRequestEnvelope::new(json!({
            "expectedUserStateRevision":current.state_revision,
            "expectedCurrentFiltersRevision":expected_revision,
            "id":incompatible.id, "expectedViewRevision":incompatible.revision
        })))
        .unwrap();
        fixture.surface.read_hook = Some(Box::new(move |surface, checkpoint| {
            assert!(checkpoint == ReadCheckpoint::ApplyPrechecked);
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let written = surface
                            .with_mutation_store(|store| {
                                store.reset_current_filters(
                                    current.state_revision,
                                    current.revision,
                                    None,
                                )
                            })
                            .unwrap();
                        assert_eq!(written.revision.get(), expected_revision);
                    })
                    .join()
                    .unwrap();
            });
        }));
        assert_eq!(
            fixture.surface.apply_saved_view(&command).unwrap_err(),
            LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::CurrentFiltersRevisionConflict,
                current.revision.get()
            )
        );
        let written = fixture
            .surface
            .with_store(|store| store.current_filters())
            .unwrap();
        assert_eq!(written.revision.get(), expected_revision);
        assert!(written.value.is_none());
    }

    #[test]
    fn active_catalog_digest_damage_is_promptly_isolated_for_library_bootstrap_and_apply() {
        let mut fixture = Fixture::new(false);
        fixture.surface.prepared_admission_wait = Duration::from_secs(2);
        let active = fixture.create_view("A", ACTIVE, "198");
        fixture.create_view("B", OTHER, "640");
        let raw = Connection::open(&fixture.path).unwrap();
        assert_eq!(
            raw.execute(
                "UPDATE catalog_targets SET accepted_semantic_hash=?1 WHERE target_id='72026/NB'",
                ["a".repeat(64)]
            )
            .unwrap(),
            1
        );
        let filters = active.content.filters().unwrap().values();
        let stamp = fixture
            .surface
            .prepared_serving
            .active_read_within(filters.term(), Duration::ZERO)
            .unwrap();
        let mut reader = fixture
            .surface
            .lock_database()
            .unwrap()
            .operational()
            .open_prepared_snapshot_reader()
            .unwrap()
            .unwrap();
        let error = reader
            .with_catalog_read(|read| check_filter_scopes(read, &stamp, fixed_time(), &[filters]))
            .unwrap_err();
        assert!(error.is_source_integrity_failure(), "{error}");
        drop(reader);
        let start = Instant::now();
        let library = data(fixture.surface.saved_views().unwrap());
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "library took {:?}",
            start.elapsed()
        );
        let start = Instant::now();
        let boot = data(
            fixture
                .surface
                .bootstrap(&SessionNonce::generate())
                .unwrap(),
        );
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "bootstrap took {:?}",
            start.elapsed()
        );
        let expected = json!([{"stableId":"FLT-C02","code":"SCOPE_UNAVAILABLE"}]);
        let first = &library["views"][0]["definition"];
        let second = &library["views"][1]["definition"];
        assert_eq!(first["content"]["status"], "REVIEW_REQUIRED");
        assert_eq!(first["content"]["reasons"], expected);
        assert_eq!(second["content"]["status"], "COMPATIBLE");
        assert_eq!(boot["state"]["savedViews"], json!([first, second]));
        assert_eq!(
            fixture
                .surface
                .apply_saved_view(&fixture.apply_body(active.id, active.revision))
                .unwrap_err(),
            LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible)
        );
        assert_eq!(fixture.surface.prepared_serving.snapshot_wait_timeouts(), 0);
        fixture.checkpoint();
    }

    #[test]
    fn missing_discovery_singleton_fails_closed_at_the_transaction_pin() {
        let fixture = Fixture::new(false);
        let view = fixture.create_view("A", ACTIVE, "198");
        fixture.create_view("B", OTHER, "640");
        let expired = fixture.create_view("C", "02025", "198");
        fixture.legacy_current(2, OTHER, "640");
        assert_eq!(
            Connection::open(&fixture.path)
                .unwrap()
                .execute("DELETE FROM catalog_discovery_state", [])
                .unwrap(),
            1
        );
        let surface = &fixture.surface;
        let library = data(surface.saved_views().unwrap());
        let boot = data(surface.bootstrap(&SessionNonce::generate()).unwrap());
        let current = data(surface.current_filters().unwrap());
        let campus = json!([{"stableId":"FLT-C02","code":"SCOPE_UNAVAILABLE"}]);
        let term = json!([{"stableId":"FLT-C01","code":"SCOPE_UNAVAILABLE"}]);
        assert_eq!(current["value"]["content"]["reasons"], campus);
        assert_eq!(current, library["currentFilters"]);
        assert_eq!(current, boot["state"]["currentFilters"]);
        assert_eq!(library["views"].as_array().unwrap().len(), 3);
        for (index, expected) in [&campus, &campus, &term].into_iter().enumerate() {
            let view = &library["views"][index]["definition"];
            assert_eq!(view["content"]["status"], "REVIEW_REQUIRED");
            assert_eq!(&view["content"]["reasons"], expected);
            assert_eq!(*view, boot["state"]["savedViews"][index]);
        }
        assert_eq!(
            surface
                .apply_saved_view(&fixture.apply_body(view.id, view.revision))
                .unwrap_err(),
            LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible)
        );
        // Opening a Catalog transaction on this schema would be an internal error.
        Connection::open(&fixture.path)
            .unwrap()
            .execute_batch("ALTER TABLE catalog_discovery_state RENAME TO unavailable_selector")
            .unwrap();
        fixture.legacy_current(2, "02025", "198");
        assert_eq!(
            data(surface.current_filters().unwrap())["value"]["content"]["reasons"],
            term
        );
        assert_eq!(
            surface
                .apply_saved_view(&fixture.apply_body(expired.id, expired.revision))
                .unwrap_err(),
            LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible)
        );
        fixture.checkpoint();
    }

    #[test]
    fn fts_capability_probe_failure_opening_a_reader_is_retryable() {
        assert_eq!(
            map_reader_open_error(StorageError::Fts5Unavailable),
            LocalSurfaceFailure::service_unavailable(LocalApiErrorCode::StorageBusy)
        );
    }

    #[test]
    fn dependency_mask_covers_each_dynamic_field_and_the_empty_filter() {
        let mask = |configure: fn(&mut FilterValuesInputV1)| {
            let mut input = FilterValuesInputV1::for_term(TermId::try_from(ACTIVE).unwrap());
            configure(&mut input);
            filter_dependency_mask(&NormalizedFilterValuesV1::try_new(input).unwrap())
        };
        assert_eq!(mask(|_| {}), 0);
        assert_eq!(mask(|f| f.subjects.push("198".try_into().unwrap())), 1);
        assert_eq!(mask(|f| f.course_number_bands.push(100)), 1);
        assert_eq!(mask(|f| f.levels.push("U".try_into().unwrap())), 1);
        assert_eq!(mask(|f| f.core.codes.push("AHO".try_into().unwrap())), 1);
        assert_eq!(
            mask(|f| f.instructors.push("Instructor".try_into().unwrap())),
            2
        );
        assert_eq!(mask(|f| f.exam_codes.push("Q".try_into().unwrap())), 2);
        assert_eq!(
            mask(|f| f.meeting_locations.locations.push("L".try_into().unwrap())),
            4
        );
        assert_eq!(mask(|f| f.text = Some("topology".try_into().unwrap())), 8);
        assert_eq!(
            mask(|f| {
                f.course_number_bands.push(100);
                f.exam_codes.push("Q".try_into().unwrap());
                f.meeting_locations.locations.push("L".try_into().unwrap());
                f.text = Some("topology".try_into().unwrap());
            }),
            15
        );
    }

    #[test]
    fn a_failed_keyword_probe_is_isolated_to_views_with_that_token_set() {
        let fixture = Fixture::new(false);
        let active = TermId::try_from(ACTIVE).unwrap();
        let views = [
            ("Healthy", "Topology 01:198:111"),
            ("Damaged", "Topology Unreadable"),
            ("Equivalent", "01:198:111 TOPOLOGY topology"),
        ]
        .map(|(name, tokens)| {
            let mut input = FilterValuesInputV1::for_term(active.clone());
            input.text = Some(tokens.try_into().unwrap());
            fixture.create_view_with_values(name, NormalizedFilterValuesV1::try_new(input).unwrap())
        });
        let filters = views
            .each_ref()
            .map(|view| view.content.filters().unwrap().values());
        let registry = &fixture.surface.prepared_serving;
        let stamp = registry
            .active_read_within(&active, Duration::ZERO)
            .unwrap();
        let mut reader = fixture
            .surface
            .lock_database()
            .unwrap()
            .operational()
            .open_prepared_snapshot_reader()
            .unwrap()
            .unwrap();
        let mut batch_sizes = Vec::new();
        let step = reader
            .with_catalog_read(|read| {
                check_filter_scopes_fail_closed(registry, &stamp, fixed_time(), &filters, |batch| {
                    batch_sizes.push(batch.len());
                    if batch
                        .iter()
                        .filter_map(|filter| filter.keywords())
                        .flat_map(|words| words.tokens())
                        .any(|token| token.eq_ignore_ascii_case("unreadable"))
                    {
                        // Model a corrupt page reached only by this vocabulary lookup.
                        return Err(StorageError::Sqlite(rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                            None,
                        ))
                        .into());
                    }
                    check_filter_scopes(read, &stamp, fixed_time(), batch)
                })
            })
            .unwrap();
        let ValidationStep::Validated(checks) = step else {
            panic!("stable admission")
        };
        let valid = FilterScopeCheck::Values(vec![]);
        assert_eq!(
            checks,
            [valid.clone(), FilterScopeCheck::CampusUnavailable, valid]
        );
        batch_sizes[1..].sort_unstable();
        assert_eq!(
            batch_sizes,
            [3, 1, 2],
            "equivalent keyword sets share one retry"
        );
    }

    #[test]
    fn section_fact_damage_has_the_same_scope_in_bootstrap_library_and_apply() {
        use bcsp_contracts::FilterSearchTextV1;
        let fixture = Fixture::new(false);
        let active = TermId::try_from(ACTIVE).unwrap();
        let mut subject = FilterValuesInputV1::for_term(active.clone());
        subject.subjects = vec!["198".try_into().unwrap()];
        let mut instructor = subject.clone();
        instructor.instructors = vec![FilterTokenV1::try_from("Instructor").unwrap()];
        let mut keyword = subject.clone();
        keyword.text = Some(FilterSearchTextV1::try_from("Topology").unwrap());
        let mut explicit = subject.clone();
        explicit.campuses = vec![CampusCode::try_from("NB").unwrap()];
        let mut other = FilterValuesInputV1::for_term(TermId::try_from(OTHER).unwrap());
        other.subjects = vec!["640".try_into().unwrap()];
        let [subject, instructor, keyword, explicit, other] =
            [subject, instructor, keyword, explicit, other]
                .map(|input| NormalizedFilterValuesV1::try_new(input).unwrap());
        let neutral =
            NormalizedFilterValuesV1::try_new(FilterValuesInputV1::for_term(active.clone()))
                .unwrap();
        let filters = [
            &other,
            &subject,
            &keyword,
            &instructor,
            &explicit,
            &other,
            &subject,
            &neutral,
        ];
        let definitions: Vec<_> = filters
            .iter()
            .enumerate()
            .map(|(index, &values)| {
                fixture.create_view_with_values(&format!("View {index}"), values.clone())
            })
            .collect();
        Connection::open(&fixture.path).unwrap().execute(
            "UPDATE catalog_sections SET canonical_facts_json = '[]' WHERE target_id='72026/NB'",
            [],
        ).unwrap();
        let registry = &fixture.surface.prepared_serving;
        let stamp = registry
            .active_read_within(&active, Duration::ZERO)
            .unwrap();
        let mut reader = fixture
            .surface
            .lock_database()
            .unwrap()
            .operational()
            .open_prepared_snapshot_reader()
            .unwrap()
            .unwrap();
        let step = reader
            .with_catalog_read(|read| {
                assert_eq!(
                    check_filter_scopes(read, &stamp, fixed_time(), &[&subject])?,
                    [FilterScopeCheck::Values(vec![])]
                );
                check_filter_scopes_fail_closed(registry, &stamp, fixed_time(), &filters, |batch| {
                    check_filter_scopes(read, &stamp, fixed_time(), batch)
                })
            })
            .unwrap();
        drop(reader);
        let ValidationStep::Validated(checks) = step else {
            panic!("stable admission")
        };
        let valid = FilterScopeCheck::Values(vec![]);
        assert_eq!(
            checks,
            [
                valid.clone(),
                valid.clone(),
                valid.clone(),
                FilterScopeCheck::CampusUnavailable,
                valid.clone(),
                valid.clone(),
                valid.clone(),
                valid,
            ]
        );
        let surface = &fixture.surface;
        let boot = data(surface.bootstrap(&SessionNonce::generate()).unwrap());
        let library = data(surface.saved_views().unwrap());
        for (index, (view, check)) in definitions.iter().zip(checks).enumerate() {
            let definition = &library["views"][index]["definition"];
            assert_eq!(definition["id"], json!(view.id));
            assert_eq!(*definition, boot["state"]["savedViews"][index]);
            let applied = surface.apply_saved_view(&fixture.apply_body(view.id, view.revision));
            if check == FilterScopeCheck::CampusUnavailable {
                assert_eq!(definition["content"]["status"], "REVIEW_REQUIRED");
                assert_eq!(
                    definition["content"]["reasons"],
                    json!([{"stableId":"FLT-C02","code":"SCOPE_UNAVAILABLE"}])
                );
                assert_eq!(
                    applied.unwrap_err(),
                    LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible)
                );
            } else {
                assert_eq!(definition["content"]["status"], "COMPATIBLE");
                assert_eq!(
                    definition["content"],
                    data(applied.unwrap())["value"]["content"]
                );
            }
        }
        fixture.checkpoint();
    }

    #[test]
    fn publication_after_wal_pin_releases_the_old_reader_and_retries_with_new_values() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut fixture = Fixture::new(false);
        fixture.surface.prepared_admission_wait = Duration::from_secs(2);
        fixture.create_view("New subject", ACTIVE, "640");
        assert_eq!(
            data(fixture.surface.saved_views().unwrap())["views"][0]["definition"]["content"]["status"],
            "REVIEW_REQUIRED"
        );
        let pins = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&pins);
        fixture.surface.read_hook = Some(Box::new(move |surface, checkpoint| {
            assert!(checkpoint == ReadCheckpoint::CatalogPinned);
            let mut primary = surface
                .database
                .try_lock()
                .expect("the independent reader released the primary mutex");
            let attempt = observed.fetch_add(1, Ordering::Relaxed);
            if attempt == 0 {
                let previous = surface.prepared_serving.snapshot().unwrap();
                let db = primary.operational_mut();
                publish_target(db, ACTIVE, "640", 40);
                surface
                    .prepared_serving
                    .publish_if_unchanged(Some(previous.generation()), snapshot(db))
                    .unwrap();
            }
            drop(primary);
            let wal = surface
                .with_mutation_store(|store| store.checkpoint_wal(WalCheckpointMode::Passive))
                .unwrap();
            assert!(wal.log_frames > 0);
            match attempt {
                0 => assert!(
                    wal.checkpointed_frames < wal.log_frames,
                    "the first reader pinned the previous publication"
                ),
                1 => assert_eq!(
                    wal.checkpointed_frames, wal.log_frames,
                    "the previous reader was released before retry"
                ),
                _ => panic!("unexpected admission retry"),
            }
        }));
        let library = data(fixture.surface.saved_views().unwrap());
        assert_eq!(pins.load(Ordering::Relaxed), 2);
        assert_eq!(
            library["views"][0]["definition"]["content"]["status"],
            "COMPATIBLE"
        );
        assert_eq!(fixture.surface.prepared_serving.snapshot_wait_timeouts(), 0);
        fixture.checkpoint();
    }

    #[test]
    fn consecutive_post_pin_changes_exhaust_one_admission_budget() {
        for budget in [Duration::ZERO, Duration::from_nanos(1)] {
            let mut fixture = Fixture::new(false);
            fixture.create_view("Active", ACTIVE, "198");
            fixture.surface.prepared_admission_wait = budget;
            let replacements = {
                let mut primary = fixture.surface.lock_database().unwrap();
                let db = primary.operational_mut();
                [71, 72].map(|id| {
                    publish_selector(db, id);
                    snapshot(db)
                })
            };
            let replacements = Mutex::new(replacements.into_iter());
            fixture.surface.read_hook = Some(Box::new(move |surface, checkpoint| {
                assert!(checkpoint == ReadCheckpoint::CatalogPinned);
                let next = replacements
                    .lock()
                    .unwrap()
                    .next()
                    .expect("at most one retry with zero remaining budget");
                let old = surface.prepared_serving.snapshot().unwrap();
                surface
                    .prepared_serving
                    .publish_if_unchanged(Some(old.generation()), next)
                    .unwrap();
            }));
            assert_eq!(
                fixture.surface.saved_views().unwrap_err(),
                LocalSurfaceFailure::service_unavailable(LocalApiErrorCode::StorageBusy)
            );
            assert_eq!(
                fixture.surface.prepared_serving.snapshot_wait_timeouts(),
                u64::from(!budget.is_zero())
            );
            fixture.checkpoint();
        }
    }

    #[test]
    fn personal_operations_validate_active_and_unloaded_terms_on_both_readers() {
        for memory in [false, true] {
            let fixture = Fixture::new(memory);
            let surface = &fixture.surface;
            let active = fixture.create_view("A", ACTIVE, "198");
            let other = fixture.create_view("B", OTHER, "640");
            for (schema, term, subject) in [(1, ACTIVE, "198"), (2, OTHER, "640")] {
                fixture.legacy_current(schema, term, subject);
                assert_eq!(
                    data(surface.current_filters().unwrap())["value"]["content"]["status"],
                    "COMPATIBLE"
                );
                let raw = fixture.legacy_current(schema, term, "999");
                let content = &data(surface.current_filters().unwrap())["value"]["content"];
                assert_eq!(content["status"], "REVIEW_REQUIRED");
                assert_eq!(content["rawSnapshot"], raw);
                assert_eq!(
                    content["reasons"],
                    json!([{"stableId":"FLT-C03","code":"DYNAMIC_VALUE_UNAVAILABLE"}])
                );
                let boot = data(surface.bootstrap(&SessionNonce::generate()).unwrap());
                assert_eq!(
                    boot["state"]["currentFilters"]["value"]["content"],
                    *content
                );
                assert_eq!(boot["state"]["activeWatchCount"], 0);
                let library = data(surface.saved_views().unwrap());
                assert_eq!(library["currentFilters"]["value"]["content"], *content);
                assert_eq!(
                    library["views"][0]["definition"]["content"]["status"],
                    "COMPATIBLE"
                );
                assert_eq!(
                    library["views"][1]["definition"]["content"]["status"],
                    "COMPATIBLE"
                );
                assert_eq!(library["views"][1]["matchState"], "MODIFIED");
                fixture.checkpoint();
            }

            for view in [&active, &other] {
                let command = fixture.apply_body(view.id, view.revision);
                let current = data(surface.apply_saved_view(&command).unwrap());
                assert_eq!(current["value"]["content"]["status"], "COMPATIBLE");
                assert_eq!(current, data(surface.current_filters().unwrap()));
                let library = data(surface.saved_views().unwrap());
                assert!(
                    library["views"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|item| item["definition"]["id"] == json!(view.id)
                            && item["matchState"] == "CLEAN")
                );
                fixture.checkpoint();
            }
            let missing = fixture.create_view("C", OTHER, "999");
            assert_eq!(
                data(surface.current_filters().unwrap())["value"]["content"]["status"],
                "COMPATIBLE"
            );
            assert_eq!(
                surface
                    .apply_saved_view(&fixture.apply_body(missing.id, missing.revision))
                    .unwrap_err(),
                LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible)
            );
        }
    }

    #[test]
    fn corrupt_target_isolated_across_library_bootstrap_and_apply_with_cas_precedence() {
        let fixture = Fixture::new(false);
        let surface = &fixture.surface;
        let healthy = fixture.create_view("A", ACTIVE, "198");
        let damaged = fixture.create_view("B", OTHER, "640");
        let raw = fixture.legacy_current(2, OTHER, "640");
        let db = Connection::open(&fixture.path).unwrap();
        db.execute("UPDATE personal_saved_views_v1 SET schema_version=2, snapshot_json=?1 WHERE view_id=?2",
            rusqlite::params![raw.to_string(), damaged.id.to_string()]).unwrap();
        db.execute(
            "UPDATE catalog_course_variants SET content_version=2 WHERE target_id='92026/NB'",
            [],
        )
        .unwrap();
        let library = data(surface.saved_views().unwrap());
        let boot = data(surface.bootstrap(&SessionNonce::generate()).unwrap());
        let current = data(surface.current_filters().unwrap());
        assert_eq!(current, library["currentFilters"]);
        assert_eq!(current, boot["state"]["currentFilters"]);
        let content = &current["value"]["content"];
        assert_eq!(content["status"], "REVIEW_REQUIRED");
        assert_eq!(content["rawSnapshot"], raw);
        assert_eq!(
            content["reasons"],
            json!([{"stableId":"FLT-C02","code":"SCOPE_UNAVAILABLE"}])
        );
        assert_eq!(
            library["views"][0]["definition"]["content"]["status"],
            "COMPATIBLE"
        );
        assert_eq!(library["views"][1]["definition"]["content"], *content);
        assert_eq!(library["views"][1]["matchState"], "REVIEW_REQUIRED");
        for i in 0..2 {
            assert_eq!(
                boot["state"]["savedViews"][i],
                library["views"][i]["definition"]
            );
        }
        let stale = fixture.apply_body(damaged.id, damaged.revision);
        assert_eq!(
            surface.apply_saved_view(&stale).unwrap_err(),
            LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible)
        );
        let applied = data(
            surface
                .apply_saved_view(&fixture.apply_body(healthy.id, healthy.revision))
                .unwrap(),
        );
        assert_eq!(
            surface.apply_saved_view(&stale).unwrap_err(),
            LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::CurrentFiltersRevisionConflict,
                applied["revision"].as_u64().unwrap()
            )
        );
        assert_eq!(
            surface
                .apply_saved_view(
                    &fixture.apply_body(damaged.id, SavedViewRevision::try_from(7).unwrap())
                )
                .unwrap_err(),
            LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::SavedViewRevisionConflict,
                damaged.revision.get()
            )
        );
        assert_eq!(
            surface
                .apply_saved_view(&fixture.apply_body(trace(99), damaged.revision))
                .unwrap_err(),
            LocalSurfaceFailure::not_found(LocalApiErrorCode::SavedViewNotFound)
        );
        fixture.checkpoint();
    }

    #[test]
    fn stamp_transition_retries_but_idle_selector_disagreement_fails_closed_on_both_readers() {
        for memory in [false, true] {
            let mut fixture = Fixture::new(memory);
            let view = fixture.create_view("A", ACTIVE, "198");
            let old = fixture.surface.prepared_serving.snapshot().unwrap();
            let replacement = {
                let mut database = fixture.surface.lock_database().unwrap();
                publish_selector(database.operational_mut(), 50);
                Cell::new(Some(snapshot(database.operational_mut())))
            };
            let attempts = Cell::new(0);
            let (_, checks) = fixture
                .surface
                .read_with_validation(
                    |store| {
                        attempts.set(attempts.get() + 1);
                        if let Some(next) = replacement.take() {
                            fixture
                                .surface
                                .prepared_serving
                                .publish_if_unchanged(Some(old.generation()), next)
                                .unwrap();
                        }
                        Ok(store.saved_view(view.id)?.unwrap())
                    },
                    |record| Ok(vec![record.content.filters().unwrap().values()]),
                )
                .unwrap();
            assert_eq!(attempts.get(), 2);
            assert_eq!(checks, [FilterScopeCheck::Values(vec![])]);
            fixture.checkpoint();

            fixture.create_view("B", "02025", "198");
            publish_selector(
                fixture.surface.lock_database().unwrap().operational_mut(),
                51,
            );
            for wait in [Duration::ZERO, Duration::from_millis(10)] {
                fixture.surface.prepared_admission_wait = wait;
                let library = data(fixture.surface.saved_views().unwrap());
                assert_eq!(
                    library["views"][0]["definition"]["content"]["reasons"],
                    json!([{"stableId":"FLT-C02","code":"SCOPE_UNAVAILABLE"}])
                );
                assert_eq!(
                    library["views"][1]["definition"]["content"]["reasons"],
                    json!([{"stableId":"FLT-C01","code":"SCOPE_UNAVAILABLE"}])
                );
                assert_eq!(fixture.surface.prepared_serving.snapshot_wait_timeouts(), 0);
                fixture.checkpoint();
            }
        }
    }

    #[test]
    fn current_schema_and_cas_conflicts_skip_the_operational_read() {
        let fixture = Fixture::new(false);
        let surface = &fixture.surface;
        let view = fixture.create_view("A", OTHER, "999");
        let stale = fixture.apply_body(view.id, view.revision);
        fixture.create_view("B", ACTIVE, "198");
        let current = surface.with_store(|s| s.current_filters()).unwrap();
        Connection::open(&fixture.path)
            .unwrap()
            .execute_batch("ALTER TABLE catalog_discovery_state RENAME TO unavailable_selector")
            .unwrap();
        assert_eq!(data(surface.current_filters().unwrap()), json!(current));
        assert_eq!(
            surface.apply_saved_view(&stale).unwrap_err(),
            LocalSurfaceFailure::revision_conflict(
                LocalApiErrorCode::CurrentFiltersRevisionConflict,
                current.revision.get()
            )
        );
        assert_eq!(
            surface
                .apply_saved_view(&fixture.apply_body(trace(99), view.revision))
                .unwrap_err(),
            LocalSurfaceFailure::not_found(LocalApiErrorCode::SavedViewNotFound)
        );
        assert_eq!(
            surface.saved_views().unwrap_err(),
            LocalSurfaceFailure::internal(LocalApiErrorCode::InternalError)
        );
        fixture.checkpoint();
    }

    #[tokio::test]
    async fn all_four_operations_admit_before_the_primary_mutex_including_current_schema() {
        let fixture = Fixture::new(false);
        let surface = &fixture.surface;
        let view = fixture.create_view("Fall", OTHER, "640");
        let worker = fixture.start_worker();
        let inactive = worker
            .demand()
            .begin_target_publication(TermCampusKey::try_new(OTHER, "NB").unwrap())
            .unwrap();
        let nonce = SessionNonce::generate();
        surface.bootstrap(&nonce).unwrap();
        surface.current_filters().unwrap();
        surface.saved_views().unwrap();
        surface
            .apply_saved_view(&fixture.apply_body(view.id, view.revision))
            .unwrap();
        drop(inactive);
        let active = worker
            .demand()
            .begin_target_publication(TermCampusKey::try_new(ACTIVE, "CM").unwrap())
            .unwrap();
        let command = fixture.apply_body(view.id, view.revision);
        std::thread::scope(|scope| {
            let primary = surface.lock_database().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let results = [
                    surface.bootstrap(&nonce),
                    surface.current_filters(),
                    surface.saved_views(),
                    surface.apply_saved_view(&command),
                ];
                tx.send(results).unwrap();
            });
            let responses = rx.recv_timeout(Duration::from_secs(2));
            drop(primary);
            for result in responses.expect("all four decisions precede the primary lock") {
                assert_eq!(
                    result.unwrap_err(),
                    LocalSurfaceFailure::service_unavailable(LocalApiErrorCode::StorageBusy)
                );
            }
        });
        drop(active);
        worker.shutdown().await;
    }

    #[tokio::test]
    async fn calendar_out_of_range_gives_term_review_after_admission() {
        let mut fixture = Fixture::new(false);
        fixture.surface.clock = || OffsetDateTime::UNIX_EPOCH;
        fixture.surface.read_hook = Some(Box::new(|_, point| {
            assert!(
                point != ReadCheckpoint::CatalogPinned,
                "the calendar resolved every queued term"
            );
        }));
        let view = fixture.create_view("Fall", OTHER, "640");
        fixture.legacy_current(1, OTHER, "640");
        let worker = fixture.start_worker();
        let demand = worker.demand();
        let fall = demand
            .begin_target_publication(TermCampusKey::try_new(OTHER, "NB").unwrap())
            .unwrap();
        let winter = demand
            .begin_target_publication(TermCampusKey::try_new("01970", "NB").unwrap())
            .unwrap();
        let expected = json!([{"stableId":"FLT-C01","code":"SCOPE_UNAVAILABLE"}]);
        let library = data(fixture.surface.saved_views().unwrap());
        assert_eq!(
            library["views"][0]["definition"]["content"]["reasons"],
            expected
        );
        assert_eq!(
            library["currentFilters"]["value"]["content"]["reasons"],
            expected
        );
        assert_eq!(
            fixture
                .surface
                .apply_saved_view(&fixture.apply_body(view.id, view.revision))
                .unwrap_err(),
            LocalSurfaceFailure::unprocessable(LocalApiErrorCode::SavedViewIncompatible)
        );
        let discovery = demand.begin_publication().unwrap();
        assert_eq!(
            fixture.surface.saved_views().unwrap_err(),
            LocalSurfaceFailure::service_unavailable(LocalApiErrorCode::StorageBusy)
        );
        drop(discovery);
        drop(winter);
        drop(fall);
        worker.shutdown().await;
    }
}
