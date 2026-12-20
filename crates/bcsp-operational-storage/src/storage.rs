use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use bcsp_contracts::{CourseGroupKey, CourseVariantKey, SectionKey, TermCampusKey, TraceId};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::migration::{apply_migrations, probe_fts5, read_migration_records, sha256_hex};
use crate::open::recover_interrupted_open_attempts;
use crate::{
    BeginRefreshAttemptCommand, CatalogCandidateOpenSnapshot, CatalogCounts,
    CatalogDeliveryRewrite, CatalogDeliveryRewriteReport, CatalogFailureAudit,
    CatalogRefreshCommand, CatalogSnapshot, CatalogTargetVersion, CourseFtsCorpusSignature,
    CourseFtsScan, CourseFtsSignatures, CourseTextSearchTokens, CourseVariantSearchHit,
    CourseVariantSearchResult, EmptySnapshotDecision, FinishRefreshFailureCommand, MigrationRecord,
    ProvenanceEntityKind, PublishOutcome, PublishedCatalogSnapshot, PublishedCourseFtsDocument,
    RefreshFailureStage, RefreshObservation, RefreshStatus, StorageError, StorageIntegrityReport,
    StorageResult, StorageTransactionState, StoredCanonicalFacts, StoredCourseGroup,
    StoredCourseVariant, StoredOccurrence, StoredProvenance, StoredSection, TargetState,
    WalCheckpointMode, WalCheckpointReport,
};

/// Upper bound SQLite keeps the `-wal` file at after a checkpoint that resets
/// the log (RESTART, TRUNCATE, or an automatic checkpoint that found no
/// reader). Applied to every writer connection: the connection that resets
/// the log is the one that truncates the file, so a read-only reader setting
/// it would have no effect.
pub const WAL_JOURNAL_SIZE_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

pub struct OperationalStorage {
    pub(crate) connection: Connection,
    recovery_key: Option<PathBuf>,
}

/// Thread-safe cancellation handle for the single operational SQLite
/// connection. Runtime owners capture this before starting blocking refresh
/// work so shutdown does not need to acquire the storage mutex first.
pub struct OperationalStorageInterruptHandle {
    inner: rusqlite::InterruptHandle,
}

impl OperationalStorageInterruptHandle {
    pub fn interrupt(&self) {
        self.inner.interrupt();
    }
}

static ACTIVE_DATABASES: OnceLock<Mutex<BTreeMap<PathBuf, usize>>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PublishFaultPoint {
    None,
    AfterServingDelete,
    BeforeCommit,
}

struct PreparedCatalogRefresh {
    command: CatalogRefreshCommand,
    semantic_sha256: String,
}

struct StagedMetadata {
    target_id: String,
    semantic_sha256: String,
    completed_at: String,
    counts: CatalogCounts,
}

impl OperationalStorage {
    pub fn interrupt_handle(&self) -> OperationalStorageInterruptHandle {
        OperationalStorageInterruptHandle {
            inner: self.connection.get_interrupt_handle(),
        }
    }

    pub fn open(path: impl AsRef<Path>) -> StorageResult<Self> {
        let path = path.as_ref();
        let connection = Connection::open(sqlite_open_path(path))?;
        let recovery_key = database_recovery_key(path);
        let mut active_databases = ACTIVE_DATABASES
            .get_or_init(|| Mutex::new(BTreeMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let should_recover = match active_databases.get_mut(&recovery_key) {
            Some(active_connections) => {
                *active_connections += 1;
                false
            }
            None => {
                active_databases.insert(recovery_key.clone(), 1);
                true
            }
        };
        let result = Self::initialize(connection, should_recover, Some(recovery_key.clone()));
        if result.is_err() {
            unregister_active_database(&mut active_databases, &recovery_key);
        }
        drop(active_databases);
        result
    }

    pub fn open_in_memory() -> StorageResult<Self> {
        let connection = Connection::open_in_memory()?;
        Self::initialize(connection, true, None)
    }

    /// Opens an independent read-only connection to the same file-backed WAL.
    ///
    /// This is intentionally unavailable for in-memory fixtures. It exists for
    /// offline/startup/post-publication prepared-snapshot construction, never as
    /// a per-request serving path.
    pub fn open_prepared_snapshot_reader(&self) -> StorageResult<Option<Self>> {
        let Some(path) = self.recovery_key.as_ref() else {
            return Ok(None);
        };
        let connection = Connection::open_with_flags(
            sqlite_open_path(path),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        probe_fts5(&connection)?;
        Ok(Some(Self {
            connection,
            recovery_key: None,
        }))
    }

    fn initialize(
        mut connection: Connection,
        recover_interrupted: bool,
        recovery_key: Option<PathBuf>,
    ) -> StorageResult<Self> {
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        // File-backed runtimes use a dedicated serving connection alongside the
        // refresh writer. WAL keeps already-published Catalog data readable while
        // a large replacement snapshot is staged and committed atomically.
        if recovery_key.is_some() {
            connection.pragma_update(None, "journal_mode", "WAL")?;
            let journal_mode = connection
                .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?;
            if !journal_mode.eq_ignore_ascii_case("wal") {
                return Err(StorageError::SqliteConfiguration("journal_mode"));
            }
            // Bounds the log FILE, not the log: SQLite only truncates it back
            // to this size after a checkpoint has reset the log, which is why
            // the maintenance policy in bcsp-application exists as well.
            let journal_size_limit = connection.pragma_update_and_check(
                None,
                "journal_size_limit",
                i64::try_from(WAL_JOURNAL_SIZE_LIMIT_BYTES)
                    .map_err(|_| StorageError::SqliteConfiguration("journal_size_limit"))?,
                |row| row.get::<_, i64>(0),
            )?;
            if u64::try_from(journal_size_limit) != Ok(WAL_JOURNAL_SIZE_LIMIT_BYTES) {
                return Err(StorageError::SqliteConfiguration("journal_size_limit"));
            }
        }
        probe_fts5(&connection)?;
        apply_migrations(&mut connection)?;
        if recover_interrupted {
            recover_interrupted_refreshes(&mut connection)?;
            recover_interrupted_open_attempts(&mut connection)?;
        }
        Ok(Self {
            connection,
            recovery_key,
        })
    }

    pub fn migration_records(&self) -> StorageResult<Vec<MigrationRecord>> {
        read_migration_records(&self.connection)
    }

    /// The configured `journal_size_limit`, or `None` for in-memory fixtures.
    pub fn wal_journal_size_limit_bytes(&self) -> StorageResult<Option<u64>> {
        if self.recovery_key.is_none() {
            return Ok(None);
        }
        let limit = self
            .connection
            .pragma_query_value(None, "journal_size_limit", |row| row.get::<_, i64>(0))?;
        Ok(u64::try_from(limit).ok())
    }

    /// Runs one WAL checkpoint through this connection.
    ///
    /// Returns `None` for in-memory fixtures, which have no log. `Restart`
    /// and `Truncate` take the WAL write lock and wait for other connections
    /// up to this connection's busy timeout, so they belong on the refresh
    /// writer, never on a serving connection while a route holds its mutex.
    /// A report with `busy == true` is not an error: it says another
    /// connection kept the checkpoint from finishing, which is exactly what
    /// the maintenance policy needs to know.
    pub fn checkpoint_wal(
        &self,
        mode: WalCheckpointMode,
    ) -> StorageResult<Option<WalCheckpointReport>> {
        if self.recovery_key.is_none() {
            return Ok(None);
        }
        let sql = format!("PRAGMA wal_checkpoint({})", mode.as_str());
        let (busy, log_frames, checkpointed_frames) =
            self.connection.query_row(&sql, [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
        Ok(Some(WalCheckpointReport {
            busy: busy != 0,
            log_frames: u64::try_from(log_frames)
                .map_err(|_| StorageError::StoredIntegerOutOfRange)?,
            checkpointed_frames: u64::try_from(checkpointed_frames)
                .map_err(|_| StorageError::StoredIntegerOutOfRange)?,
        }))
    }

    /// The transaction this connection is holding right now.
    ///
    /// Every public method of this type is expected to leave the connection
    /// in [`StorageTransactionState::None`]: a lingering `Read` pins the WAL
    /// read mark and stops every checkpoint from making progress.
    pub fn transaction_state(&self) -> StorageResult<StorageTransactionState> {
        Ok(match self.connection.transaction_state(None::<&str>)? {
            rusqlite::TransactionState::None => StorageTransactionState::None,
            rusqlite::TransactionState::Read => StorageTransactionState::Read,
            rusqlite::TransactionState::Write => StorageTransactionState::Write,
            _ => return Err(StorageError::SqliteConfiguration("transaction_state")),
        })
    }

    pub fn operational_table_names(&self) -> StorageResult<Vec<String>> {
        let mut statement = self.connection.prepare(
            "SELECT name FROM sqlite_schema
             WHERE type IN ('table', 'view')
               AND name NOT LIKE 'sqlite_%'
               AND name NOT LIKE 'catalog_course_fts_%'
             ORDER BY name",
        )?;
        let rows = statement.query_map([], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn begin_refresh_attempt(
        &mut self,
        command: &BeginRefreshAttemptCommand,
    ) -> StorageResult<()> {
        validate_timestamp("started_at", &command.started_at)?;
        validate_optional_sha256(
            "source_content_sha256",
            command.source_content_sha256.as_deref(),
        )?;
        let source_bytes = optional_u64_to_i64(command.source_bytes)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_target(&transaction, &command.target, &command.started_at)?;
        insert_or_update_started_observation(
            &transaction,
            command.observation_id,
            &command.target,
            &command.started_at,
            command.source_content_sha256.as_deref(),
            source_bytes,
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn finish_refresh_failure(
        &mut self,
        command: &FinishRefreshFailureCommand,
    ) -> StorageResult<()> {
        self.finish_refresh_failure_with_audit(command, None)
    }

    /// Atomically finish a failed Catalog attempt and retain its bounded HTTP audit evidence.
    pub fn finish_refresh_failure_with_audit(
        &mut self,
        command: &FinishRefreshFailureCommand,
        audit: Option<&CatalogFailureAudit>,
    ) -> StorageResult<()> {
        validate_timestamp("completed_at", &command.completed_at)?;
        validate_optional_sha256(
            "source_content_sha256",
            command.source_content_sha256.as_deref(),
        )?;
        validate_safe_code("error_code", &command.error_code)?;
        validate_diagnostic_token(command.diagnostic_token.as_deref())?;
        if let Some(audit) = audit {
            validate_catalog_failure_audit(audit)?;
        }
        let source_bytes = optional_u64_to_i64(command.source_bytes)?;
        let decoded_bytes = optional_u64_to_i64(audit.and_then(|audit| audit.decoded_bytes))?;

        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let observation_id = command.observation_id.to_string();
        let (started_at, status, stored_source_content_sha256, stored_source_bytes) = transaction
            .query_row(
                "SELECT started_at, status, source_content_sha256, source_bytes
                 FROM catalog_refresh_observations
                 WHERE observation_id = ?1",
                [&observation_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or(StorageError::ObservationNotFound(command.observation_id))?;
        if status != "STARTED" && status != "STAGED" {
            return Err(StorageError::ObservationNotStarted(command.observation_id));
        }
        validate_timestamp_order(&started_at, &command.completed_at)?;
        validate_source_metadata_compatibility(
            stored_source_content_sha256.as_deref(),
            command.source_content_sha256.as_deref(),
            stored_source_bytes,
            source_bytes,
        )?;
        clear_staging(&transaction, command.observation_id)?;
        transaction.execute(
            "UPDATE catalog_refresh_observations
             SET status = 'FAILED', completed_at = ?2,
                 source_content_sha256 = COALESCE(source_content_sha256, ?3),
                 source_bytes = COALESCE(source_bytes, ?4),
                 error_stage = ?5, error_code = ?6, diagnostic_token = ?7,
                 http_status = ?8, content_type = ?9, content_encoding = ?10,
                 decoded_bytes = ?11, error_detail = ?12
             WHERE observation_id = ?1",
            params![
                observation_id,
                command.completed_at,
                command.source_content_sha256,
                source_bytes,
                command.stage.as_str(),
                command.error_code,
                command.diagnostic_token,
                audit.and_then(|audit| audit.http_status).map(i64::from),
                audit.and_then(|audit| audit.content_type.as_deref()),
                audit.and_then(|audit| audit.content_encoding.as_deref()),
                decoded_bytes,
                audit.and_then(|audit| audit.error_chain.as_deref()),
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Read the HTTP audit attached to one failed Catalog observation.
    pub fn catalog_failure_audit(
        &self,
        observation_id: &TraceId,
    ) -> StorageResult<Option<CatalogFailureAudit>> {
        let observation_trace_id = *observation_id;
        let observation_id = observation_trace_id.to_string();
        let row = self
            .connection
            .query_row(
                "SELECT http_status, content_type, content_encoding, decoded_bytes, error_detail
                 FROM catalog_refresh_observations
                 WHERE observation_id = ?1",
                [&observation_id],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or(StorageError::ObservationNotFound(observation_trace_id))?;
        if row == (None, None, None, None, None) {
            return Ok(None);
        }
        let audit = CatalogFailureAudit {
            http_status: row
                .0
                .map(|value| {
                    u16::try_from(value).map_err(|_| StorageError::StoredIntegerOutOfRange)
                })
                .transpose()?,
            content_type: row.1,
            content_encoding: row.2,
            decoded_bytes: row.3.map(i64_to_u64).transpose()?,
            error_chain: row.4,
        };
        validate_stored_catalog_failure_audit(&audit)?;
        Ok(Some(audit))
    }

    /// Stages and publishes a normalized Catalog in one transaction.
    ///
    /// `derivation_version` identifies the derivation rule that produced the snapshot's
    /// derived delivery columns; it is stamped only when serving rows are actually replaced.
    pub fn apply_catalog_refresh(
        &mut self,
        command: CatalogRefreshCommand,
        empty_decision: EmptySnapshotDecision,
        derivation_version: u32,
    ) -> StorageResult<PublishOutcome> {
        validate_derivation_version(derivation_version)?;
        self.ensure_catalog_attempt_started(&command)?;
        let completed_at = command.completed_at.clone();
        let observation_id = command.observation_id;
        let prepared = match prepare_catalog_refresh(command) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.record_failure_best_effort(
                    &observation_id,
                    &completed_at,
                    RefreshFailureStage::Normalization,
                    "STORAGE_PROJECTION_INVALID",
                );
                return Err(error);
            }
        };
        let result = self.stage_and_publish(
            prepared,
            empty_decision,
            derivation_version,
            PublishFaultPoint::None,
        );
        if result.is_err() {
            self.record_failure_best_effort(
                &observation_id,
                &completed_at,
                RefreshFailureStage::Publish,
                "STORAGE_PUBLISH_FAILED",
            );
        }
        result
    }

    pub fn stage_catalog_refresh(&mut self, command: CatalogRefreshCommand) -> StorageResult<()> {
        self.ensure_catalog_attempt_started(&command)?;
        let completed_at = command.completed_at.clone();
        let observation_id = command.observation_id;
        let prepared = match prepare_catalog_refresh(command) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.record_failure_best_effort(
                    &observation_id,
                    &completed_at,
                    RefreshFailureStage::Normalization,
                    "STORAGE_PROJECTION_INVALID",
                );
                return Err(error);
            }
        };
        let result = (|| {
            let transaction = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            stage_prepared_catalog_refresh(&transaction, &prepared)?;
            transaction.commit()?;
            Ok(())
        })();
        if result.is_err() {
            self.record_failure_best_effort(
                &observation_id,
                &completed_at,
                RefreshFailureStage::Publish,
                "STORAGE_STAGE_FAILED",
            );
        }
        result
    }

    /// Publishes a previously staged Catalog.
    ///
    /// `derivation_version` identifies the derivation rule of the binary that staged the
    /// snapshot (staging never survives a restart, so it is always the running binary's
    /// rule); it is stamped only when serving rows are actually replaced.
    pub fn publish_staged_refresh(
        &mut self,
        observation_id: &TraceId,
        empty_decision: EmptySnapshotDecision,
        derivation_version: u32,
    ) -> StorageResult<PublishOutcome> {
        validate_derivation_version(derivation_version)?;
        let observation_id_text = observation_id.to_string();
        let completed_at = self
            .connection
            .query_row(
                "SELECT completed_at FROM catalog_refresh_observations
                 WHERE observation_id = ?1 AND status = 'STAGED'",
                [&observation_id_text],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .ok_or(StorageError::ObservationNotStaged(*observation_id))?;
        let result = self.publish_staged_with_fault(
            *observation_id,
            empty_decision,
            derivation_version,
            PublishFaultPoint::None,
        );
        if result.is_err() {
            self.record_failure_best_effort(
                observation_id,
                &completed_at,
                RefreshFailureStage::Publish,
                "STORAGE_PUBLISH_FAILED",
            );
        }
        result
    }

    /// Builds the exact Open reconciliation input for a staged Catalog without publishing it.
    ///
    /// The candidate version is derived from the same semantic/version rules as publication. A
    /// suspect empty replacement returns `None`, because no new Catalog/Open pair may be formed.
    pub fn candidate_open_catalog_snapshot(
        &mut self,
        observation_id: &TraceId,
        empty_decision: EmptySnapshotDecision,
    ) -> StorageResult<Option<CatalogCandidateOpenSnapshot>> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let metadata = load_staged_metadata(&transaction, *observation_id)?;
        let target = target_from_id(&metadata.target_id)?;
        let row = transaction.query_row(
            "SELECT current_content_version, accepted_semantic_hash,
                    group_count, variant_count, section_count, occurrence_count
             FROM catalog_targets WHERE target_id = ?1",
            [&metadata.target_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )?;
        let base_content_version = i64_to_u64(row.0)?;
        let retained_counts = CatalogCounts {
            course_groups: i64_to_u64(row.2)?,
            course_variants: i64_to_u64(row.3)?,
            sections: i64_to_u64(row.4)?,
            occurrences: i64_to_u64(row.5)?,
        };
        let incoming_empty = metadata.counts == CatalogCounts::default();
        let baseline_nonempty = retained_counts != CatalogCounts::default();
        if incoming_empty && base_content_version > 0 && baseline_nonempty {
            transaction.commit()?;
            return Ok(None);
        }
        if !incoming_empty
            && empty_decision != EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty
        {
            return Err(StorageError::InvalidCommand {
                field: "empty_decision",
                reason: "non-empty snapshots require the non-empty publication decision",
            });
        }
        let changed = base_content_version == 0
            || row.1.as_deref() != Some(metadata.semantic_sha256.as_str());
        let initial_selector_membership_requested = incoming_empty
            && base_content_version == 0
            && empty_decision
                == EmptySnapshotDecision::AcceptInitialSelectorConfirmedEmpty(
                    crate::InitialEmptyProof::CurrentSelectorMembership,
                );
        let initial_valid_empty = initial_selector_membership_requested
            && current_selector_contains_target(&transaction, &metadata.target_id)?;
        if incoming_empty && base_content_version == 0 && !initial_valid_empty {
            return Err(StorageError::InvalidCommand {
                field: "empty_decision",
                reason: "a first valid empty requires current persisted selector membership",
            });
        }
        if incoming_empty
            && base_content_version > 0
            && !baseline_nonempty
            && empty_decision != EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty
        {
            return Err(StorageError::InvalidCommand {
                field: "empty_decision",
                reason: "an established empty target accepts only an unchanged empty decision",
            });
        }
        if incoming_empty && base_content_version > 0 && changed {
            return Err(StorageError::InvalidCommand {
                field: "empty_decision",
                reason: "an established empty target accepts only an unchanged empty snapshot",
            });
        }
        let content_version = if changed {
            base_content_version
                .checked_add(1)
                .ok_or(StorageError::StoredIntegerOutOfRange)?
        } else {
            base_content_version
        };
        let mut statement = transaction.prepare(
            "SELECT section_index FROM catalog_staging_sections
             WHERE observation_id = ?1 ORDER BY section_index",
        )?;
        let indices = statement
            .query_map([observation_id.to_string()], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let sections = indices
            .into_iter()
            .map(|index| {
                SectionKey::try_new(target.term().as_str(), target.campus().as_str(), &index)
                    .map_err(StorageError::Identity)
            })
            .collect::<StorageResult<Vec<_>>>()?;
        drop(statement);
        transaction.commit()?;
        Ok(Some(CatalogCandidateOpenSnapshot {
            observation_id: *observation_id,
            base_content_version,
            catalog: crate::OpenCatalogSnapshot {
                target,
                content_version,
                sections,
            },
        }))
    }

    pub fn target_state(&self, target: &TermCampusKey) -> StorageResult<Option<TargetState>> {
        load_target_state(&self.connection, target)
    }

    pub fn published_catalog_snapshot(
        &mut self,
        target: &TermCampusKey,
    ) -> StorageResult<Option<PublishedCatalogSnapshot>> {
        self.read_catalog_snapshot(target, |json| Ok(serde_json::from_str(&json)?))
    }

    /// Keep section and occurrence documents encoded until projection. This
    /// avoids retaining every meeting twice in two expanded JSON trees.
    pub fn published_catalog_for_projection(
        &mut self,
        target: &TermCampusKey,
    ) -> StorageResult<Option<PublishedCatalogSnapshot<String>>> {
        self.read_catalog_snapshot(target, |json| {
            // Discovery can reuse a catalog without projecting these rows.
            // Apply the full reader's syntax and nesting checks before reuse.
            let _: serde_json::Value = serde_json::from_str(&json)?;
            Ok(json.into_owned())
        })
    }

    fn read_catalog_snapshot<F>(
        &mut self,
        target: &TermCampusKey,
        decode_facts: impl Fn(Cow<'_, str>) -> StorageResult<F>,
    ) -> StorageResult<Option<PublishedCatalogSnapshot<F>>> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let Some(state) = load_target_state(&transaction, target)? else {
            transaction.commit()?;
            return Ok(None);
        };
        if state.current_content_version == 0 {
            transaction.commit()?;
            return Ok(None);
        }
        let publication =
            state
                .last_published
                .ok_or(StorageError::MissingPublishedObservation {
                    scope: "catalog publication",
                })?;
        if publication.resulting_content_version != Some(state.current_content_version) {
            return Err(StorageError::InconsistentPublishedVersion {
                entity_kind: "publication observation",
            });
        }
        let snapshot = load_catalog_snapshot(
            &transaction,
            target,
            state.current_content_version,
            decode_facts,
        )?;
        require_catalog_counts(state.counts, snapshot.counts())?;
        let recomputed_semantic_sha256 = snapshot_content_sha256(target, &snapshot)?;
        require_catalog_hash(
            state.accepted_semantic_sha256.as_deref(),
            &recomputed_semantic_sha256,
        )?;
        let published = PublishedCatalogSnapshot {
            target: target.clone(),
            content_version: state.current_content_version,
            publication,
            snapshot,
        };
        transaction.commit()?;
        Ok(Some(published))
    }

    pub fn refresh_observation(
        &self,
        observation_id: &TraceId,
    ) -> StorageResult<Option<RefreshObservation>> {
        load_refresh_observation(&self.connection, observation_id)
    }

    /// Every `catalog_targets` row with its current content version.
    ///
    /// This covers targets that are absent from the current selector and targets that
    /// have never published (`current_content_version == 0`), unlike the selector-derived
    /// discovery enumeration.
    pub fn catalog_target_versions(&self) -> StorageResult<Vec<CatalogTargetVersion>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT target_id, current_content_version FROM catalog_targets ORDER BY target_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.map(|row| {
            let (target_id, content_version) = row?;
            Ok(CatalogTargetVersion {
                target: target_from_id(&target_id)?,
                current_content_version: i64_to_u64(content_version)?,
            })
        })
        .collect()
    }

    /// Returns one target's in-place derivation stamp. Legacy rows use rule version 1.
    pub fn catalog_derivation_version(&self, target: &TermCampusKey) -> StorageResult<u32> {
        load_derivation_version(&self.connection, target)
    }

    /// The derivation version stamped on each target, keyed by target.
    ///
    /// A target without a row was last written by the legacy v1 derivation rule.
    pub fn catalog_derivation_versions(&self) -> StorageResult<BTreeMap<TermCampusKey, u32>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT target_id, derivation_version FROM catalog_derivation_state")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.map(|row| {
            let (target_id, version) = row?;
            let version = stored_derivation_version(version)?;
            Ok((target_from_id(&target_id)?, version))
        })
        .collect()
    }

    /// Rewrites the derived delivery columns of a published target in place and stamps
    /// its derivation version, in one IMMEDIATE transaction.
    ///
    /// Every listed row must match exactly one published serving row (section,
    /// occurrence, and the occurrence's `canonicalFacts` provenance detail); otherwise
    /// the whole rewrite is rolled back. Content versions, canonical hashes, the accepted
    /// semantic hash, checkpoints, counts, FTS, staging and Open tables are never touched,
    /// so `published_catalog_snapshot` and the Open gate identities stay valid.
    pub fn rewrite_catalog_delivery(
        &mut self,
        target: &TermCampusKey,
        rewrite: &CatalogDeliveryRewrite,
    ) -> StorageResult<CatalogDeliveryRewriteReport> {
        validate_derivation_version(rewrite.derivation_version)?;
        if rewrite.stamped_at.is_empty() {
            return Err(StorageError::InvalidCommand {
                field: "stamped_at",
                reason: "must be a non-empty timestamp",
            });
        }
        for section in &rewrite.sections {
            if section.key.target() != *target {
                return Err(StorageError::InvalidCommand {
                    field: "sections",
                    reason: "section key must belong to the rewritten target",
                });
            }
            validate_wire_token(
                "delivery_modality",
                &section.delivery_modality,
                MODALITY_WIRE_VALUES,
            )?;
            validate_wire_token(
                "synchronicity",
                &section.synchronicity,
                SYNCHRONICITY_WIRE_VALUES,
            )?;
        }
        for occurrence in &rewrite.occurrences {
            if occurrence.section_key.target() != *target {
                return Err(StorageError::InvalidCommand {
                    field: "occurrences",
                    reason: "section key must belong to the rewritten target",
                });
            }
            if occurrence.occurrence_key.is_empty() {
                return Err(StorageError::InvalidCommand {
                    field: "occurrence_key",
                    reason: "must be non-empty",
                });
            }
            validate_wire_token(
                "occurrence_kind",
                &occurrence.occurrence_kind,
                OCCURRENCE_KIND_WIRE_VALUES,
            )?;
            validate_wire_token("modality", &occurrence.modality, MODALITY_WIRE_VALUES)?;
            validate_wire_token(
                "synchronicity",
                &occurrence.synchronicity,
                SYNCHRONICITY_WIRE_VALUES,
            )?;
            validate_wire_token(
                "evidence",
                &occurrence.evidence,
                OCCURRENCE_EVIDENCE_WIRE_VALUES,
            )?;
            validate_safe_code("normalization_reason", &occurrence.normalization_reason)?;
        }

        let target_id = target_id(target);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let target_row = transaction
            .query_row(
                "SELECT current_content_version, last_published_observation_id
                 FROM catalog_targets WHERE target_id = ?1",
                [&target_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?
            .ok_or(StorageError::CatalogTargetNotPublished)?;
        let content_version = i64_to_u64(target_row.0)?;
        if content_version == 0 && !(rewrite.sections.is_empty() && rewrite.occurrences.is_empty())
        {
            return Err(StorageError::CatalogTargetNotPublished);
        }
        let version = u64_to_i64(content_version)?;

        for section in &rewrite.sections {
            let changed = transaction.execute(
                "UPDATE catalog_sections
                 SET delivery_modality = ?3, synchronicity = ?4
                 WHERE target_id = ?1 AND section_index = ?2 AND content_version = ?5",
                params![
                    target_id,
                    section.key.index().as_str(),
                    section.delivery_modality,
                    section.synchronicity,
                    version,
                ],
            )?;
            if changed != 1 {
                return Err(StorageError::InvalidStoredProjection {
                    table: "catalog_sections",
                    field: "delivery rewrite",
                    reason: "did not match exactly one published section row",
                });
            }
        }
        for occurrence in &rewrite.occurrences {
            let changed = transaction.execute(
                "UPDATE catalog_occurrences
                 SET occurrence_kind = ?4, modality = ?5, synchronicity = ?6,
                     evidence = ?7, normalization_reason = ?8
                 WHERE target_id = ?1 AND section_index = ?2 AND occurrence_key = ?3
                   AND content_version = ?9",
                params![
                    target_id,
                    occurrence.section_key.index().as_str(),
                    occurrence.occurrence_key,
                    occurrence.occurrence_kind,
                    occurrence.modality,
                    occurrence.synchronicity,
                    occurrence.evidence,
                    occurrence.normalization_reason,
                    version,
                ],
            )?;
            if changed != 1 {
                return Err(StorageError::InvalidStoredProjection {
                    table: "catalog_occurrences",
                    field: "delivery rewrite",
                    reason: "did not match exactly one published occurrence row",
                });
            }
            // The occurrence provenance entity key is the SectionKey display
            // form ("{term}/{campus}/{index}") joined with the occurrence key.
            let entity_key = format!("{}/{}", occurrence.section_key, occurrence.occurrence_key);
            let changed = transaction.execute(
                "UPDATE catalog_provenance
                 SET detail_json = json_set(detail_json,
                     '$.normalizationReason', ?3, '$.evidence', ?4)
                 WHERE target_id = ?1 AND entity_kind = 'OCCURRENCE' AND entity_key = ?2
                   AND field_name = 'canonicalFacts' AND content_version = ?5",
                params![
                    target_id,
                    entity_key,
                    occurrence.normalization_reason,
                    occurrence.evidence,
                    version,
                ],
            )?;
            if changed != 1 {
                return Err(StorageError::InvalidStoredProjection {
                    table: "catalog_provenance",
                    field: "delivery rewrite",
                    reason: "did not match exactly one published occurrence provenance row",
                });
            }
        }
        stamp_derivation_state(
            &transaction,
            &target_id,
            rewrite.derivation_version,
            &rewrite.stamped_at,
            target_row.1.as_deref(),
        )?;
        transaction.commit()?;
        Ok(CatalogDeliveryRewriteReport {
            target: target.clone(),
            derivation_version: rewrite.derivation_version,
            sections_rewritten: rewrite.sections.len() as u64,
            occurrences_rewritten: rewrite.occurrences.len() as u64,
        })
    }

    pub fn serving_section_keys(&self, target: &TermCampusKey) -> StorageResult<Vec<SectionKey>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT section_index FROM catalog_sections
             WHERE target_id = ?1 ORDER BY section_index",
        )?;
        let indexes = statement.query_map([target_id(target)], |row| row.get::<_, String>(0))?;
        indexes
            .map(|index| {
                let index = index?;
                SectionKey::try_new(target.term().as_str(), target.campus().as_str(), &index)
                    .map_err(StorageError::from)
            })
            .collect()
    }

    pub fn sections(&self, target: &TermCampusKey) -> StorageResult<Vec<StoredSection>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT section_index, course_string, fingerprint, section_number,
                    catalog_status, section_course_type, delivery_modality,
                    synchronicity, canonical_facts_json, canonical_sha256
             FROM catalog_sections WHERE target_id = ?1
             ORDER BY section_index",
        )?;
        let rows = statement.query_map([target_id(target)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
            ))
        })?;
        rows.map(|row| {
            let row = row?;
            let group =
                CourseGroupKey::try_new(target.term().as_str(), target.campus().as_str(), &row.1)?;
            Ok(StoredSection {
                key: SectionKey::try_new(target.term().as_str(), target.campus().as_str(), &row.0)?,
                variant_key: CourseVariantKey::try_new(group, &row.2)?,
                section_number: row.3,
                catalog_status: row.4,
                section_course_type: row.5,
                delivery_modality: row.6,
                synchronicity: row.7,
                canonical_facts: serde_json::from_str(&row.8)?,
                canonical_sha256: row.9,
            })
        })
        .collect()
    }

    pub fn canonical_facts(
        &self,
        target: &TermCampusKey,
    ) -> StorageResult<Vec<StoredCanonicalFacts>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT entity_kind, entity_key, canonical_facts_json FROM (
                 SELECT 'COURSE_GROUP' AS entity_kind, course_string AS entity_key,
                        canonical_facts_json
                 FROM catalog_course_groups WHERE target_id = ?1
                 UNION ALL
                 SELECT 'COURSE_VARIANT', course_string || '/' || fingerprint,
                        canonical_facts_json
                 FROM catalog_course_variants WHERE target_id = ?1
                 UNION ALL
                 SELECT 'SECTION', section_index, canonical_facts_json
                 FROM catalog_sections WHERE target_id = ?1
                 UNION ALL
                 SELECT 'OCCURRENCE', section_index || '/' || occurrence_key,
                        canonical_facts_json
                 FROM catalog_occurrences WHERE target_id = ?1
             ) ORDER BY entity_kind, entity_key",
        )?;
        let rows = statement.query_map([target_id(target)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (kind, entity_key, json) = row?;
            let entity_kind = match kind.as_str() {
                "COURSE_GROUP" => crate::ProvenanceEntityKind::CourseGroup,
                "COURSE_VARIANT" => crate::ProvenanceEntityKind::CourseVariant,
                "SECTION" => crate::ProvenanceEntityKind::Section,
                "OCCURRENCE" => crate::ProvenanceEntityKind::Occurrence,
                _ => {
                    return Err(StorageError::InvalidCommand {
                        field: "entity_kind",
                        reason: "stored canonical fact kind is invalid",
                    });
                }
            };
            Ok(StoredCanonicalFacts {
                entity_kind,
                entity_key,
                canonical_facts: serde_json::from_str(&json)?,
            })
        })
        .collect()
    }

    pub fn course_variants(
        &self,
        target: &TermCampusKey,
    ) -> StorageResult<Vec<StoredCourseVariant>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT course_string, fingerprint, subject_code, course_number, title,
                    description, credits_summary, supplement, search_document,
                    canonical_sha256, raw_multiplicity, canonical_facts_json
             FROM catalog_course_variants WHERE target_id = ?1
             ORDER BY course_string, fingerprint",
        )?;
        let rows = statement.query_map([target_id(target)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, String>(11)?,
            ))
        })?;
        rows.map(|row| {
            let row = row?;
            let group =
                CourseGroupKey::try_new(target.term().as_str(), target.campus().as_str(), &row.0)?;
            Ok(StoredCourseVariant {
                key: CourseVariantKey::try_new(group, &row.1)?,
                subject_code: row.2,
                course_number: row.3,
                title: row.4,
                description: row.5,
                credits_summary: row.6,
                supplement: row.7,
                search_document: row.8,
                canonical_sha256: row.9,
                raw_multiplicity: u32::try_from(row.10)
                    .map_err(|_| StorageError::StoredIntegerOutOfRange)?,
                canonical_facts: serde_json::from_str(&row.11)?,
            })
        })
        .collect()
    }

    pub fn search_course_variants(
        &mut self,
        target: &TermCampusKey,
        content_version: u64,
        tokens: &CourseTextSearchTokens,
    ) -> StorageResult<CourseVariantSearchResult> {
        if content_version == 0 {
            return Err(StorageError::InvalidCommand {
                field: "content_version",
                reason: "must identify a published catalog version",
            });
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let current_version = transaction
            .prepare_cached(
                "SELECT current_content_version FROM catalog_targets WHERE target_id = ?1",
            )?
            .query_row([target_id(target)], |row| row.get::<_, i64>(0))
            .optional()?
            .map(i64_to_u64)
            .transpose()?;
        let Some(current_version) = current_version.filter(|version| *version > 0) else {
            return Err(StorageError::CatalogTargetNotPublished);
        };
        if current_version != content_version {
            return Err(StorageError::CatalogContentVersionMismatch {
                requested: content_version,
                current: current_version,
            });
        }

        let fts_query = fts5_literal_and_query(tokens);
        let ordered_keys = {
            let mut statement = transaction.prepare_cached(
                "SELECT f.course_string, f.fingerprint
                 FROM catalog_course_fts AS f
                 JOIN catalog_course_variants AS v
                   ON v.target_id = f.target_id
                  AND v.course_string = f.course_string
                  AND v.fingerprint = f.fingerprint
                 JOIN catalog_targets AS t ON t.target_id = f.target_id
                 WHERE catalog_course_fts MATCH ?1
                   AND f.target_id = ?2
                   AND f.content_version = ?3
                   AND v.content_version = ?3
                   AND t.current_content_version = ?3
                 ORDER BY bm25(catalog_course_fts),
                          f.course_string COLLATE BINARY,
                          f.fingerprint COLLATE BINARY",
            )?;
            let rows = statement.query_map(
                params![fts_query, target_id(target), u64_to_i64(content_version)?],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?;
            rows.map(|row| {
                let (course_string, fingerprint) = row?;
                let group = CourseGroupKey::try_new(
                    target.term().as_str(),
                    target.campus().as_str(),
                    &course_string,
                )?;
                CourseVariantKey::try_new(group, &fingerprint).map_err(StorageError::from)
            })
            .collect::<StorageResult<Vec<_>>>()?
        };
        let hits = ordered_keys
            .into_iter()
            .enumerate()
            .map(|(rank, key)| {
                Ok(CourseVariantSearchHit {
                    key,
                    fts_rank: u32::try_from(rank)
                        .map_err(|_| StorageError::StoredIntegerOutOfRange)?,
                })
            })
            .collect::<StorageResult<Vec<_>>>()?;
        transaction.commit()?;
        Ok(CourseVariantSearchResult {
            target: target.clone(),
            content_version,
            hits,
        })
    }

    /// Exports the exact documents used by the published FTS5 projection for
    /// one fixed Catalog version. The caller may use these rows only to build
    /// an immutable prepared serving index with the same tokenizer/ranking
    /// contract.
    pub fn published_course_fts_documents(
        &mut self,
        target: &TermCampusKey,
        content_version: u64,
    ) -> StorageResult<Vec<PublishedCourseFtsDocument>> {
        if content_version == 0 {
            return Err(StorageError::InvalidCommand {
                field: "content_version",
                reason: "must identify a published catalog version",
            });
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let current_version = transaction
            .prepare_cached(
                "SELECT current_content_version FROM catalog_targets WHERE target_id = ?1",
            )?
            .query_row([target_id(target)], |row| row.get::<_, i64>(0))
            .optional()?
            .map(i64_to_u64)
            .transpose()?;
        let Some(current_version) = current_version.filter(|version| *version > 0) else {
            return Err(StorageError::CatalogTargetNotPublished);
        };
        if current_version != content_version {
            return Err(StorageError::CatalogContentVersionMismatch {
                requested: content_version,
                current: current_version,
            });
        }

        let documents = {
            let mut statement = transaction.prepare_cached(
                "SELECT f.course_string, f.fingerprint, f.content_version, f.document
                   FROM catalog_course_fts AS f
                   JOIN catalog_course_variants AS v
                     ON v.target_id = f.target_id
                    AND v.course_string = f.course_string
                    AND v.fingerprint = f.fingerprint
                   JOIN catalog_targets AS t ON t.target_id = f.target_id
                  WHERE f.target_id = ?1
                    AND f.content_version = ?2
                    AND v.content_version = ?2
                    AND t.current_content_version = ?2
                  ORDER BY f.course_string COLLATE BINARY,
                           f.fingerprint COLLATE BINARY",
            )?;
            let rows = statement.query_map(
                params![target_id(target), u64_to_i64(content_version)?],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )?;
            rows.map(|row| {
                let (course_string, fingerprint, version, document) = row?;
                let group = CourseGroupKey::try_new(
                    target.term().as_str(),
                    target.campus().as_str(),
                    &course_string,
                )?;
                Ok(PublishedCourseFtsDocument {
                    key: CourseVariantKey::try_new(group, &fingerprint)?,
                    content_version: i64_to_u64(version)?,
                    document,
                })
            })
            .collect::<StorageResult<Vec<_>>>()?
        };
        transaction.commit()?;
        Ok(documents)
    }

    /// Exports the complete authoritative FTS5 corpus, including targets that
    /// are not visible in the current product term window. FTS5 `bm25()` uses
    /// table-wide corpus statistics before the target predicate is applied, so
    /// a prepared index must contain every row to preserve ranking exactly.
    pub fn visit_all_course_fts_documents(
        &self,
        mut visit: impl FnMut(PublishedCourseFtsDocument) -> StorageResult<()>,
    ) -> StorageResult<CourseFtsCorpusSignature> {
        Ok(self
            .walk_fts_rows(None, false, false, || Ok(()), |doc, _| visit(doc))?
            .0
            .signatures
            .corpus)
    }

    pub fn visit_course_fts_with_signatures(
        &self,
        target: Option<&TermCampusKey>,
        mut visit: impl FnMut(PublishedCourseFtsDocument) -> StorageResult<()>,
    ) -> StorageResult<CourseFtsSignatures> {
        Ok(self
            .walk_fts_rows(target, true, false, || Ok(()), |doc, _| visit(doc))?
            .0
            .signatures)
    }

    /// Streams bounded batches in authoritative row order. The digest at each
    /// boundary covers the entire prefix, including keys, versions and text.
    /// A recoverable scan reports rejected owners; consumers must discard any
    /// earlier rows they received for those owners.
    pub fn visit_prepared_fts_chunks(
        &self,
        isolate: bool,
        check: impl FnMut() -> StorageResult<()>,
        mut visit: impl FnMut(&[PublishedCourseFtsDocument], [u8; 32]) -> StorageResult<()>,
    ) -> StorageResult<CourseFtsScan> {
        let mut chunk = Vec::new();
        let mut bytes = 0_usize;
        let (report, tail) = self.walk_fts_rows(None, true, isolate, check, |doc, digest| {
            bytes = bytes.saturating_add(doc.document.len());
            chunk.push(doc);
            if chunk.len() == 128 || bytes >= 256 * 1024 {
                visit(&chunk, digest.checkpoint())?;
                chunk.clear();
                bytes = 0;
            }
            Ok(())
        })?;
        if !chunk.is_empty() {
            visit(&chunk, tail)?;
        }
        Ok(report)
    }

    /// Rechecks the same partitions without buffering documents or building an index.
    pub fn verify_course_fts(
        &self,
        isolate: bool,
        check: impl FnMut() -> StorageResult<()>,
    ) -> StorageResult<CourseFtsScan> {
        Ok(self
            .walk_fts_rows(None, true, isolate, check, |_, _| Ok(()))?
            .0)
    }

    fn walk_fts_rows(
        &self,
        target: Option<&TermCampusKey>,
        by_target: bool,
        isolate: bool,
        mut check: impl FnMut() -> StorageResult<()>,
        mut visit: impl FnMut(PublishedCourseFtsDocument, &FtsDigest) -> StorageResult<()>,
    ) -> StorageResult<(CourseFtsScan, [u8; 32])> {
        let sql = if target.is_some() {
            "SELECT target_id, course_string, fingerprint, content_version, document
             FROM catalog_course_fts WHERE target_id = ?1 ORDER BY rowid"
        } else {
            "SELECT target_id, course_string, fingerprint, content_version, document
             FROM catalog_course_fts ORDER BY rowid"
        };
        let mut statement = self.connection.prepare_cached(sql)?;
        let mut rows = statement.query(rusqlite::params_from_iter(target.map(target_id)))?;
        let mut global = FtsDigest::default();
        let mut targets = BTreeMap::<TermCampusKey, FtsDigest>::new();
        let mut has_unassigned_rows = false;
        let mut failed_targets = BTreeSet::new();
        while let Some(row) = rows.next()? {
            check()?;
            // Failure here cannot safely be assigned to any campus.
            let owner = || -> StorageResult<_> {
                let stored: String = row.get(0)?;
                Ok((target_from_id(&stored)?, stored))
            };
            let (owner, stored_target) = match owner() {
                Ok(pair) => pair,
                Err(_) if isolate => {
                    has_unassigned_rows = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if failed_targets.contains(&owner) {
                continue;
            }
            let result = decode_fts_document(row, &owner).and_then(|document| {
                let fields: [&[u8]; 5] = [
                    stored_target.as_bytes(),
                    document.key.group().course_string().as_str().as_bytes(),
                    document.key.fingerprint().as_str().as_bytes(),
                    &document.content_version.to_le_bytes(),
                    document.document.as_bytes(),
                ];
                if by_target {
                    let digest = match targets.get_mut(&owner) {
                        Some(existing) => existing,
                        None => targets.entry(owner.clone()).or_default(),
                    };
                    digest.update(&fields, document.document.len())?;
                }
                global.update(&fields, document.document.len())?;
                Ok(document)
            });
            match result {
                Ok(document) => visit(document, &global)?,
                Err(_) if isolate => {
                    targets.remove(&owner);
                    failed_targets.insert(owner);
                }
                Err(error) => return Err(error),
            }
        }
        let tail = global.checkpoint();
        let by_target: BTreeMap<_, _> = targets
            .into_iter()
            .map(|(key, digest)| (key, digest.finish()))
            .collect();
        let corpus = if failed_targets.is_empty() {
            global.finish()
        } else {
            // Late corruption can invalidate already visited rows of one owner.
            // Compose the fingerprint exclusively from complete healthy partitions.
            let mut healthy = FtsDigest::default();
            healthy.hash.update(b"bcsp-fts/healthy-partitions/v1");
            for (key, part) in &by_target {
                hash_fts_corpus_field(&mut healthy.hash, target_id(key).as_bytes())?;
                hash_fts_corpus_field(&mut healthy.hash, part.sha256.as_bytes())?;
                healthy.rows = healthy
                    .rows
                    .checked_add(part.row_count)
                    .ok_or(StorageError::StoredIntegerOutOfRange)?;
                healthy.bytes = healthy
                    .bytes
                    .checked_add(part.document_bytes)
                    .ok_or(StorageError::StoredIntegerOutOfRange)?;
            }
            healthy.finish()
        };
        Ok((
            CourseFtsScan {
                has_unassigned_rows,
                signatures: CourseFtsSignatures { corpus, by_target },
                failed_targets,
            },
            tail,
        ))
    }

    pub fn course_fts_corpus_signature(&self) -> StorageResult<CourseFtsCorpusSignature> {
        self.visit_all_course_fts_documents(|_| Ok(()))
    }

    /// Returns literal terms produced by the exact unicode61 tokenizer that
    /// backs the currently published course FTS rows. The instance vocabulary
    /// retains rowid, allowing target/version scoping instead of leaking terms
    /// from another catalog publication.
    pub fn published_course_fts_terms(
        &mut self,
        target: &TermCampusKey,
        content_version: u64,
        query: Option<&str>,
        limit: usize,
    ) -> StorageResult<Vec<String>> {
        if content_version == 0 || limit == 0 {
            return Err(StorageError::InvalidCommand {
                field: "filter_options",
                reason: "requires a published content version and nonzero limit",
            });
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let current_version = transaction
            .prepare_cached(
                "SELECT current_content_version FROM catalog_targets WHERE target_id = ?1",
            )?
            .query_row([target_id(target)], |row| row.get::<_, i64>(0))
            .optional()?
            .map(i64_to_u64)
            .transpose()?;
        let Some(current_version) = current_version.filter(|version| *version > 0) else {
            return Err(StorageError::CatalogTargetNotPublished);
        };
        if current_version != content_version {
            return Err(StorageError::CatalogContentVersionMismatch {
                requested: content_version,
                current: current_version,
            });
        }

        transaction.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS temp.catalog_course_fts_vocab
             USING fts5vocab(main, catalog_course_fts, instance);",
        )?;
        let query = query.unwrap_or("");
        let sql_limit = i64::try_from(limit).map_err(|_| StorageError::StoredIntegerOutOfRange)?;
        let terms = {
            let mut statement = transaction.prepare_cached(
                "SELECT DISTINCT vocab.term
                   FROM temp.catalog_course_fts_vocab AS vocab
                   JOIN catalog_course_fts AS f ON f.rowid = vocab.doc
                   JOIN catalog_targets AS t ON t.target_id = f.target_id
                  WHERE f.target_id = ?1
                    AND f.content_version = ?2
                    AND t.current_content_version = ?2
                    AND (?3 = '' OR instr(lower(vocab.term), lower(?3)) > 0)
                  ORDER BY vocab.term COLLATE NOCASE, vocab.term COLLATE BINARY
                  LIMIT ?4",
            )?;
            let rows = statement.query_map(
                params![
                    target_id(target),
                    u64_to_i64(content_version)?,
                    query,
                    sql_limit
                ],
                |row| row.get::<_, String>(0),
            )?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        transaction.commit()?;
        Ok(terms)
    }

    /// Streams the target/version vocabulary into the dictionary used by a
    /// prepared build. Its caller rechecks the full FTS signature before publication.
    pub fn course_fts_term_set(
        &self,
        target: &TermCampusKey,
        version: u64,
    ) -> StorageResult<BTreeSet<String>> {
        if version == 0 {
            return Err(StorageError::InvalidCommand {
                field: "content_version",
                reason: "requires a published Catalog",
            });
        }
        self.connection.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS temp.catalog_course_fts_vocab USING fts5vocab(main, catalog_course_fts, instance)")?;
        let mut stmt = self.connection.prepare_cached(
            "SELECT DISTINCT vocab.term FROM temp.catalog_course_fts_vocab AS vocab
             JOIN catalog_course_fts AS f ON f.rowid = vocab.doc
             WHERE f.target_id = ?1 AND f.content_version = ?2",
        )?;
        Ok(stmt
            .query_map(params![target_id(target), u64_to_i64(version)?], |row| {
                row.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Tests one exact tokenizer term against a fixed published Catalog
    /// content version. Unlike filter-option discovery, this lookup has no
    /// result window whose ordering could hide a valid selected value.
    pub fn published_course_fts_term_exists(
        &mut self,
        target: &TermCampusKey,
        content_version: u64,
        term: &str,
    ) -> StorageResult<bool> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let found =
            published_fts_term_exists(&transaction, &target_id(target), content_version, term)?;
        transaction.commit()?;
        Ok(found)
    }

    pub fn integrity_report(
        &self,
        target: &TermCampusKey,
    ) -> StorageResult<StorageIntegrityReport> {
        let target_id = target_id(target);
        let foreign_key_violations = self.connection.query_row(
            "SELECT count(*) FROM pragma_foreign_key_check",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        let missing_fts_rows = self.connection.query_row(
            "SELECT count(*) FROM catalog_course_variants v
             WHERE v.target_id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM catalog_course_fts f
                 WHERE f.target_id = v.target_id
                   AND f.course_string = v.course_string
                   AND f.fingerprint = v.fingerprint
             )",
            [&target_id],
            |row| row.get::<_, i64>(0),
        )?;
        let orphan_fts_rows = self.connection.query_row(
            "SELECT count(*) FROM catalog_course_fts f
             WHERE f.target_id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM catalog_course_variants v
                 WHERE v.target_id = f.target_id
                   AND v.course_string = f.course_string
                   AND v.fingerprint = f.fingerprint
             )",
            [&target_id],
            |row| row.get::<_, i64>(0),
        )?;
        let duplicate_fts_rows = self.connection.query_row(
            "SELECT COALESCE(sum(excess), 0) FROM (
                 SELECT count(*) - 1 AS excess
                 FROM catalog_course_fts
                 WHERE target_id = ?1
                 GROUP BY target_id, course_string, fingerprint
                 HAVING count(*) > 1
             )",
            [&target_id],
            |row| row.get::<_, i64>(0),
        )?;
        let version_mismatched_fts_rows = self.connection.query_row(
            "SELECT count(*) FROM catalog_course_fts f
             JOIN catalog_course_variants v
               ON v.target_id = f.target_id
              AND v.course_string = f.course_string
              AND v.fingerprint = f.fingerprint
             WHERE f.target_id = ?1 AND f.content_version != v.content_version",
            [&target_id],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(StorageIntegrityReport {
            foreign_key_violations: i64_to_u64(foreign_key_violations)?,
            missing_fts_rows: i64_to_u64(missing_fts_rows)?,
            orphan_fts_rows: i64_to_u64(orphan_fts_rows)?,
            duplicate_fts_rows: i64_to_u64(duplicate_fts_rows)?,
            version_mismatched_fts_rows: i64_to_u64(version_mismatched_fts_rows)?,
        })
    }

    pub fn staged_payload_count(&self) -> StorageResult<u64> {
        let count = self.connection.query_row(
            "SELECT count(*) FROM catalog_staging_payloads",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        i64_to_u64(count)
    }

    fn ensure_catalog_attempt_started(
        &mut self,
        command: &CatalogRefreshCommand,
    ) -> StorageResult<()> {
        self.begin_refresh_attempt(&BeginRefreshAttemptCommand {
            observation_id: command.observation_id,
            target: command.target.clone(),
            started_at: command.started_at.clone(),
            source_content_sha256: Some(command.source_content_sha256.clone()),
            source_bytes: Some(command.source_bytes),
        })
    }

    fn stage_and_publish(
        &mut self,
        prepared: PreparedCatalogRefresh,
        empty_decision: EmptySnapshotDecision,
        derivation_version: u32,
        fault: PublishFaultPoint,
    ) -> StorageResult<PublishOutcome> {
        let observation_id = prepared.command.observation_id;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        stage_prepared_catalog_refresh(&transaction, &prepared)?;
        let outcome = publish_staged(
            &transaction,
            observation_id,
            empty_decision,
            derivation_version,
            fault,
        )?;
        transaction.commit()?;
        Ok(outcome)
    }

    fn publish_staged_with_fault(
        &mut self,
        observation_id: TraceId,
        empty_decision: EmptySnapshotDecision,
        derivation_version: u32,
        fault: PublishFaultPoint,
    ) -> StorageResult<PublishOutcome> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = publish_staged(
            &transaction,
            observation_id,
            empty_decision,
            derivation_version,
            fault,
        )?;
        transaction.commit()?;
        Ok(outcome)
    }

    fn record_failure_best_effort(
        &mut self,
        observation_id: &TraceId,
        completed_at: &str,
        stage: RefreshFailureStage,
        error_code: &str,
    ) {
        let _ = self.finish_refresh_failure(&FinishRefreshFailureCommand {
            observation_id: *observation_id,
            completed_at: completed_at.to_owned(),
            stage,
            source_content_sha256: None,
            source_bytes: None,
            error_code: error_code.to_owned(),
            diagnostic_token: None,
        });
    }
}

fn decode_fts_document(
    row: &rusqlite::Row<'_>,
    owner: &TermCampusKey,
) -> StorageResult<PublishedCourseFtsDocument> {
    let group = CourseGroupKey::try_new(
        owner.term().as_str(),
        owner.campus().as_str(),
        &row.get::<_, String>(1)?,
    )?;
    let content_version = i64_to_u64(row.get(3)?)?;
    if content_version == 0 {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_course_fts",
            field: "content_version",
            reason: "expected a published version",
        });
    }
    Ok(PublishedCourseFtsDocument {
        key: CourseVariantKey::try_new(group, &row.get::<_, String>(2)?)?,
        content_version,
        document: row.get(4)?,
    })
}

#[derive(Default)]
struct FtsDigest {
    hash: Sha256,
    rows: u64,
    bytes: u64,
}

impl FtsDigest {
    fn checkpoint(&self) -> [u8; 32] {
        self.hash.clone().finalize().into()
    }
    fn update(&mut self, fields: &[&[u8]], bytes: usize) -> StorageResult<()> {
        let next_rows = self
            .rows
            .checked_add(1)
            .ok_or(StorageError::StoredIntegerOutOfRange)?;
        let next_bytes = self
            .bytes
            .checked_add(u64::try_from(bytes).map_err(|_| StorageError::StoredIntegerOutOfRange)?)
            .ok_or(StorageError::StoredIntegerOutOfRange)?;
        for field in fields {
            hash_fts_corpus_field(&mut self.hash, field)?;
        }
        self.rows = next_rows;
        self.bytes = next_bytes;
        Ok(())
    }
    fn finish(self) -> CourseFtsCorpusSignature {
        CourseFtsCorpusSignature {
            row_count: self.rows,
            document_bytes: self.bytes,
            sha256: format!("{:x}", self.hash.finalize()),
        }
    }
}

fn hash_fts_corpus_field(hasher: &mut Sha256, field: &[u8]) -> StorageResult<()> {
    let length = u64::try_from(field.len()).map_err(|_| StorageError::StoredIntegerOutOfRange)?;
    hasher.update(length.to_le_bytes());
    hasher.update(field);
    Ok(())
}

impl Drop for OperationalStorage {
    fn drop(&mut self) {
        let Some(recovery_key) = self.recovery_key.as_ref() else {
            return;
        };
        let Some(active_databases) = ACTIVE_DATABASES.get() else {
            return;
        };
        let mut active_databases = active_databases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unregister_active_database(&mut active_databases, recovery_key);
    }
}

/// The path SQLite is asked to open, as a plain drive path.
///
/// On Windows, `Path::canonicalize` yields a verbatim path (`\\?\C:\...`).
/// SQLite's Windows VFS treats every path that starts with two backslashes as
/// a UNC path and then locks the WAL-index through ONE file handle shared by
/// every connection of the process, with per-connection bookkeeping of which
/// shared locks are held. That bookkeeping races (SQLite 3.53 `winShmLock`
/// takes the OS lock after leaving the node mutex): two readers taking the
/// same read lock at once stack two OS locks and later release one, after
/// which no checkpoint can backfill a single frame until the process exits.
/// A plain drive path gets one lock handle per connection, which needs no
/// such bookkeeping. `\\?\UNC\...` paths are left alone: a real share goes
/// through the shared handle whatever the spelling.
fn sqlite_open_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    {
        if let Some(rest) = path.to_str().and_then(|path| path.strip_prefix(r"\\?\")) {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
            {
                return Cow::Owned(PathBuf::from(rest));
            }
        }
    }
    Cow::Borrowed(path)
}

fn database_recovery_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|directory| directory.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    })
}

fn unregister_active_database(
    active_databases: &mut BTreeMap<PathBuf, usize>,
    recovery_key: &Path,
) {
    let Some(active_connections) = active_databases.get_mut(recovery_key) else {
        return;
    };
    *active_connections -= 1;
    if *active_connections == 0 {
        active_databases.remove(recovery_key);
    }
}

pub(crate) fn parse_stored_trace_id(
    table: &'static str,
    column: &'static str,
    value: &str,
) -> StorageResult<TraceId> {
    value
        .parse()
        .map_err(|_| StorageError::InvalidStoredTraceId { table, column })
}

pub(crate) fn parse_optional_stored_trace_id(
    table: &'static str,
    column: &'static str,
    value: Option<String>,
) -> StorageResult<Option<TraceId>> {
    value
        .as_deref()
        .map(|value| parse_stored_trace_id(table, column, value))
        .transpose()
}

pub(crate) fn validate_stored_timestamp(
    table: &'static str,
    column: &'static str,
    value: &str,
) -> StorageResult<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|_| StorageError::InvalidStoredTimestamp { table, column })
}

fn load_refresh_observation(
    connection: &Connection,
    observation_id: &TraceId,
) -> StorageResult<Option<RefreshObservation>> {
    let observation_id_text = observation_id.to_string();
    let row = connection
        .prepare_cached(
            "SELECT t.term_id, t.campus_code, o.attempt_sequence,
                    o.started_at, o.completed_at,
                    o.status, o.source_content_sha256, o.semantic_sha256, o.source_bytes,
                    o.group_count, o.variant_count, o.section_count, o.occurrence_count,
                    o.changed, o.resulting_content_version, o.retained_observation_id,
                    o.error_stage, o.error_code, o.diagnostic_token
             FROM catalog_refresh_observations o
             JOIN catalog_targets t ON t.target_id = o.target_id
             WHERE o.observation_id = ?1",
        )?
        .query_row([&observation_id_text], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<i64>>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, i64>(12)?,
                row.get::<_, Option<bool>>(13)?,
                row.get::<_, Option<i64>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, Option<String>>(17)?,
                row.get::<_, Option<String>>(18)?,
            ))
        })
        .optional()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let started = validate_stored_timestamp("catalog_refresh_observations", "started_at", &row.3)?;
    if let Some(completed_at) = row.4.as_deref() {
        let completed = validate_stored_timestamp(
            "catalog_refresh_observations",
            "completed_at",
            completed_at,
        )?;
        if completed < started {
            return Err(StorageError::InvalidStoredProjection {
                table: "catalog_refresh_observations",
                field: "completed_at",
                reason: "must not precede started_at",
            });
        }
    }
    let status = RefreshStatus::parse(&row.5).ok_or(StorageError::UnknownRefreshStatus)?;
    if (status == RefreshStatus::Started) != row.4.is_none() {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_refresh_observations",
            field: "completed_at",
            reason: "must be absent only while an observation is STARTED",
        });
    }
    if let Some(value) = row.6.as_deref() {
        stored_sha256(
            "catalog_refresh_observations",
            "source_content_sha256",
            value,
        )?;
    }
    if let Some(value) = row.7.as_deref() {
        stored_sha256("catalog_refresh_observations", "semantic_sha256", value)?;
    }
    Ok(Some(RefreshObservation {
        observation_id: *observation_id,
        target: TermCampusKey::try_new(&row.0, &row.1)?,
        attempt_sequence: i64_to_u64(row.2)?,
        started_at: row.3,
        completed_at: row.4,
        status,
        source_content_sha256: row.6,
        semantic_sha256: row.7,
        source_bytes: row.8.map(i64_to_u64).transpose()?,
        counts: CatalogCounts {
            course_groups: i64_to_u64(row.9)?,
            course_variants: i64_to_u64(row.10)?,
            sections: i64_to_u64(row.11)?,
            occurrences: i64_to_u64(row.12)?,
        },
        changed: row.13,
        resulting_content_version: row.14.map(i64_to_u64).transpose()?,
        retained_observation_id: parse_optional_stored_trace_id(
            "catalog_refresh_observations",
            "retained_observation_id",
            row.15,
        )?,
        error_stage: row.16,
        error_code: row.17,
        diagnostic_token: row.18,
    }))
}

fn stored_derivation_version(version: i64) -> StorageResult<u32> {
    u32::try_from(version)
        .ok()
        .filter(|&version| version > 0)
        .ok_or(StorageError::InvalidStoredProjection {
            table: "catalog_derivation_state",
            field: "derivation_version",
            reason: "is outside the supported range",
        })
}

pub(super) fn load_derivation_version(
    connection: &Connection,
    target: &TermCampusKey,
) -> StorageResult<u32> {
    let stamp = connection
        .prepare_cached(
            "SELECT derivation_version FROM catalog_derivation_state WHERE target_id = ?1",
        )?
        .query_row([target_id(target)], |row| row.get(0))
        .optional()?;
    stored_derivation_version(stamp.unwrap_or(1))
}

pub(super) fn load_target_state(
    connection: &Connection,
    target: &TermCampusKey,
) -> StorageResult<Option<TargetState>> {
    load_target_state_at_version(connection, target, None)
}

pub(super) fn load_target_state_at_version(
    connection: &Connection,
    target: &TermCampusKey,
    requested: Option<u64>,
) -> StorageResult<Option<TargetState>> {
    let row = connection
        .prepare_cached(
            "SELECT current_content_version, last_attempt_sequence,
                    accepted_semantic_hash,
                    group_count, variant_count, section_count, occurrence_count,
                    last_attempt_observation_id, last_success_observation_id,
                    last_published_observation_id, last_nonempty_observation_id,
                    pending_empty_observation_id
             FROM catalog_targets WHERE target_id = ?1",
        )?
        .query_row([target_id(target)], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })
        .optional()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let current_content_version = i64_to_u64(row.0)?;
    if let Some(requested) = requested {
        if current_content_version == 0 {
            return Err(StorageError::CatalogTargetNotPublished);
        }
        if current_content_version != requested {
            return Err(StorageError::CatalogContentVersionMismatch {
                requested,
                current: current_content_version,
            });
        }
    }
    let last_attempt_observation_id =
        parse_optional_stored_trace_id("catalog_targets", "last_attempt_observation_id", row.7)?;
    let last_success_observation_id =
        parse_optional_stored_trace_id("catalog_targets", "last_success_observation_id", row.8)?;
    let last_published_observation_id =
        parse_optional_stored_trace_id("catalog_targets", "last_published_observation_id", row.9)?;
    let last_nonempty_observation_id =
        parse_optional_stored_trace_id("catalog_targets", "last_nonempty_observation_id", row.10)?;
    let pending_empty_observation_id =
        parse_optional_stored_trace_id("catalog_targets", "pending_empty_observation_id", row.11)?;
    let load = |pointer: Option<&TraceId>| -> StorageResult<Option<RefreshObservation>> {
        match pointer {
            Some(pointer) => load_refresh_observation(connection, pointer)?
                .ok_or(StorageError::MissingPublishedObservation {
                    scope: "target-state pointer",
                })
                .map(Some),
            None => Ok(None),
        }
    };
    let last_attempt = load(last_attempt_observation_id.as_ref())?;
    let last_success = load(last_success_observation_id.as_ref())?;
    let last_published = load(last_published_observation_id.as_ref())?;
    let last_nonempty = load(last_nonempty_observation_id.as_ref())?;
    let pending_empty = load(pending_empty_observation_id.as_ref())?;
    for observation in [
        last_attempt.as_ref(),
        last_success.as_ref(),
        last_published.as_ref(),
        last_nonempty.as_ref(),
        pending_empty.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if observation.target != *target {
            return Err(StorageError::InvalidStoredProjection {
                table: "catalog_targets",
                field: "observation pointer",
                reason: "points outside the target",
            });
        }
    }
    if let Some(value) = row.2.as_deref() {
        stored_sha256("catalog_targets", "accepted_semantic_hash", value)?;
    }
    if current_content_version > 0 && last_published.is_none() {
        return Err(StorageError::MissingPublishedObservation {
            scope: "catalog publication",
        });
    }
    let last_attempt_sequence = i64_to_u64(row.1)?;
    if (last_attempt_sequence == 0) != last_attempt.is_none() {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "last_attempt_observation_id",
            reason: "must agree with whether an attempt sequence exists",
        });
    }
    if last_attempt
        .as_ref()
        .is_some_and(|observation| observation.attempt_sequence != last_attempt_sequence)
    {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "last_attempt_sequence",
            reason: "does not match the latest attempt observation",
        });
    }
    if last_success.as_ref().is_some_and(|observation| {
        !matches!(
            observation.status,
            RefreshStatus::AppliedChanged
                | RefreshStatus::AppliedUnchanged
                | RefreshStatus::EmptyValidInitial
                | RefreshStatus::EmptySuspectRetained
        ) || observation.completed_at.is_none()
            || observation.resulting_content_version != Some(current_content_version)
    }) {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "last_success_observation_id",
            reason: "does not point to a completed successful response for the current version",
        });
    }
    if last_published.as_ref().is_some_and(|observation| {
        !matches!(
            observation.status,
            RefreshStatus::AppliedChanged
                | RefreshStatus::AppliedUnchanged
                | RefreshStatus::EmptyValidInitial
        ) || observation.completed_at.is_none()
            || observation.resulting_content_version != Some(current_content_version)
    }) {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "last_published_observation_id",
            reason: "does not point to a completed publication for the current version",
        });
    }
    if last_nonempty.as_ref().is_some_and(|observation| {
        !matches!(
            observation.status,
            RefreshStatus::AppliedChanged | RefreshStatus::AppliedUnchanged
        ) || observation.counts == CatalogCounts::default()
            || observation.completed_at.is_none()
    }) {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "last_nonempty_observation_id",
            reason: "does not point to a completed nonempty publication",
        });
    }
    if pending_empty.as_ref().is_some_and(|observation| {
        observation.status != RefreshStatus::EmptySuspectRetained
            || observation.completed_at.is_none()
            || observation.resulting_content_version != Some(current_content_version)
    }) {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "pending_empty_observation_id",
            reason: "does not point to retained suspect-empty evidence",
        });
    }
    Ok(Some(TargetState {
        target: target.clone(),
        last_attempt_sequence,
        current_content_version,
        accepted_semantic_sha256: row.2,
        counts: CatalogCounts {
            course_groups: i64_to_u64(row.3)?,
            course_variants: i64_to_u64(row.4)?,
            sections: i64_to_u64(row.5)?,
            occurrences: i64_to_u64(row.6)?,
        },
        last_attempt_observation_id,
        last_success_observation_id,
        last_published_observation_id,
        last_nonempty_observation_id,
        pending_empty_observation_id,
        last_attempt,
        last_success,
        last_published,
        last_nonempty,
        pending_empty,
    }))
}

pub(super) fn require_catalog_counts(
    expected: CatalogCounts,
    actual: CatalogCounts,
) -> StorageResult<()> {
    if expected != actual {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "entity counts",
            reason: "do not match published serving rows",
        });
    }
    Ok(())
}

pub(super) fn require_catalog_hash(accepted: Option<&str>, actual: &str) -> StorageResult<()> {
    if accepted != Some(actual) {
        return Err(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "accepted_semantic_hash",
            reason: "does not match published serving rows",
        });
    }
    Ok(())
}

pub(super) fn require_catalog_version(
    connection: &Connection,
    target_id: &str,
    requested: u64,
) -> StorageResult<()> {
    if requested == 0 {
        return Err(StorageError::InvalidCommand {
            field: "content_version",
            reason: "requires a published Catalog",
        });
    }
    let current = crate::open::load_current_catalog_version(connection, target_id)?;
    if current != requested {
        return Err(StorageError::CatalogContentVersionMismatch { requested, current });
    }
    Ok(())
}

pub(super) fn published_fts_term_exists(
    connection: &Connection,
    target_id: &str,
    version: u64,
    term: &str,
) -> StorageResult<bool> {
    if version == 0 || term.is_empty() {
        return Err(StorageError::InvalidCommand {
            field: "dynamic_filter_validation",
            reason: "requires a published content version and nonempty exact term",
        });
    }
    require_catalog_version(connection, target_id, version)?;
    connection.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.catalog_course_fts_vocab
         USING fts5vocab(main, catalog_course_fts, instance);",
    )?;
    // unicode61 folds ASCII in indexed terms. The direct equality enables an fts5vocab term seek.
    Ok(connection
        .prepare_cached(
            "SELECT EXISTS (
             SELECT 1 FROM temp.catalog_course_fts_vocab AS v
             JOIN catalog_course_fts AS f ON f.rowid = v.doc
             WHERE f.target_id = ?1 AND f.content_version = ?2
               AND v.term = lower(?3)
               AND lower(v.term) = lower(?3)
         )",
        )?
        .query_row(params![target_id, u64_to_i64(version)?, term], |row| {
            row.get(0)
        })?)
}

pub(super) fn require_published_version(
    entity_kind: &'static str,
    actual: i64,
    expected: u64,
) -> StorageResult<()> {
    if i64_to_u64(actual)? != expected {
        return Err(StorageError::InconsistentPublishedVersion { entity_kind });
    }
    Ok(())
}

pub(super) fn parse_provenance_kind(value: &str) -> StorageResult<ProvenanceEntityKind> {
    match value {
        "COURSE_GROUP" => Ok(ProvenanceEntityKind::CourseGroup),
        "COURSE_VARIANT" => Ok(ProvenanceEntityKind::CourseVariant),
        "SECTION" => Ok(ProvenanceEntityKind::Section),
        "OCCURRENCE" => Ok(ProvenanceEntityKind::Occurrence),
        _ => Err(StorageError::InvalidStoredProjection {
            table: "catalog_provenance",
            field: "entity_kind",
            reason: "is not a supported provenance entity kind",
        }),
    }
}

fn stored_wire_token(
    table: &'static str,
    field: &'static str,
    value: &str,
    allowed: &[&str],
) -> StorageResult<()> {
    if !allowed.contains(&value) {
        return Err(StorageError::InvalidStoredProjection {
            table,
            field,
            reason: "is not an exact shared-contract wire value",
        });
    }
    Ok(())
}

pub(super) fn validate_section_delivery(modality: &str, synchronicity: &str) -> StorageResult<()> {
    stored_wire_token(
        "catalog_sections",
        "delivery_modality",
        modality,
        MODALITY_WIRE_VALUES,
    )?;
    stored_wire_token(
        "catalog_sections",
        "synchronicity",
        synchronicity,
        SYNCHRONICITY_WIRE_VALUES,
    )
}

pub(super) fn row_text<'a>(row: &'a Row<'_>, column: usize) -> rusqlite::Result<&'a str> {
    Ok(row.get_ref(column)?.as_str()?)
}

pub(super) fn optional_row_text<'a>(
    row: &'a Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<&'a str>> {
    Ok(row.get_ref(column)?.as_str_or_null()?)
}

// Both occurrence queries select these fifteen metadata columns in the same order.
pub(super) fn validate_occurrence_metadata(row: &Row<'_>, version: u64) -> StorageResult<()> {
    const TABLE: &str = "catalog_occurrences";
    require_published_version("occurrence", row.get(14)?, version)?;
    stored_sha256(TABLE, "raw_sha256", row_text(row, 13)?)?;
    let time_knowledge = row_text(row, 6)?;
    for (field, value, allowed) in [
        ("time_knowledge", time_knowledge, TIME_KNOWLEDGE_WIRE_VALUES),
        ("requiredness", row_text(row, 7)?, REQUIREDNESS_WIRE_VALUES),
        (
            "occurrence_kind",
            row_text(row, 8)?,
            OCCURRENCE_KIND_WIRE_VALUES,
        ),
        ("modality", row_text(row, 9)?, MODALITY_WIRE_VALUES),
        (
            "synchronicity",
            row_text(row, 10)?,
            SYNCHRONICITY_WIRE_VALUES,
        ),
        (
            "evidence",
            row_text(row, 11)?,
            OCCURRENCE_EVIDENCE_WIRE_VALUES,
        ),
    ] {
        stored_wire_token(TABLE, field, value, allowed)?;
    }
    validate_safe_code("normalization_reason", row_text(row, 12)?).map_err(|_| {
        StorageError::InvalidStoredProjection {
            table: TABLE,
            field: "normalization_reason",
            reason: "is not a bounded stable diagnostic code",
        }
    })?;
    u32::try_from(row.get::<_, i64>(2)?).map_err(|_| StorageError::StoredIntegerOutOfRange)?;
    optional_row_text(row, 3)?;
    let minute = |column: usize, field| -> StorageResult<Option<u16>> {
        row.get::<_, Option<i64>>(column)?
            .map(u16::try_from)
            .transpose()
            .map_err(|_| StorageError::InvalidStoredProjection {
                table: TABLE,
                field,
                reason: "is outside the supported minute range",
            })
    };
    validate_occurrence_time_projection(
        time_knowledge,
        minute(4, "start_minute")?,
        minute(5, "end_minute")?,
    )
    .map_err(|_| StorageError::InvalidStoredProjection {
        table: TABLE,
        field: "time projection",
        reason: "is inconsistent with time knowledge",
    })
}

pub(crate) fn stored_sha256(
    table: &'static str,
    field: &'static str,
    value: &str,
) -> StorageResult<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(StorageError::InvalidStoredProjection {
            table,
            field,
            reason: "is not canonical lowercase SHA-256 hex",
        });
    }
    Ok(())
}

fn load_catalog_snapshot<F>(
    connection: &Connection,
    target: &TermCampusKey,
    content_version: u64,
    decode_facts: impl Fn(Cow<'_, str>) -> StorageResult<F>,
) -> StorageResult<CatalogSnapshot<F>> {
    let target_id = target_id(target);
    let mut group_statement = connection.prepare_cached(
        "SELECT course_string, canonical_facts_json, content_version
         FROM catalog_course_groups WHERE target_id = ?1 ORDER BY course_string",
    )?;
    let course_groups = group_statement
        .query_map([&target_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .map(|row| {
            let (course_string, canonical_facts, version) = row?;
            require_published_version("course group", version, content_version)?;
            Ok(StoredCourseGroup {
                key: CourseGroupKey::try_new(
                    target.term().as_str(),
                    target.campus().as_str(),
                    &course_string,
                )?,
                canonical_facts: serde_json::from_str(&canonical_facts)?,
            })
        })
        .collect::<StorageResult<Vec<_>>>()?;

    let mut variant_statement = connection.prepare_cached(
        "SELECT course_string, fingerprint, subject_code, course_number, title,
                description, credits_summary, supplement, search_document,
                canonical_sha256, raw_multiplicity, canonical_facts_json, content_version
         FROM catalog_course_variants WHERE target_id = ?1
         ORDER BY course_string, fingerprint",
    )?;
    let course_variants = variant_statement
        .query_map([&target_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, i64>(12)?,
            ))
        })?
        .map(|row| {
            let row = row?;
            require_published_version("course variant", row.12, content_version)?;
            stored_sha256("catalog_course_variants", "canonical_sha256", &row.9)?;
            let group =
                CourseGroupKey::try_new(target.term().as_str(), target.campus().as_str(), &row.0)?;
            Ok(StoredCourseVariant {
                key: CourseVariantKey::try_new(group, &row.1)?,
                subject_code: row.2,
                course_number: row.3,
                title: row.4,
                description: row.5,
                credits_summary: row.6,
                supplement: row.7,
                search_document: row.8,
                canonical_sha256: row.9,
                raw_multiplicity: u32::try_from(row.10)
                    .map_err(|_| StorageError::StoredIntegerOutOfRange)?,
                canonical_facts: serde_json::from_str(&row.11)?,
            })
        })
        .collect::<StorageResult<Vec<_>>>()?;

    let mut section_statement = connection.prepare_cached(
        "SELECT section_index, course_string, fingerprint, section_number,
                catalog_status, section_course_type, delivery_modality, synchronicity,
                canonical_facts_json, canonical_sha256, content_version
         FROM catalog_sections WHERE target_id = ?1 ORDER BY section_index",
    )?;
    let sections = section_statement
        .query_map([&target_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
            ))
        })?
        .map(|row| {
            let row = row?;
            require_published_version("section", row.10, content_version)?;
            stored_sha256("catalog_sections", "canonical_sha256", &row.9)?;
            validate_section_delivery(&row.6, &row.7)?;
            let group =
                CourseGroupKey::try_new(target.term().as_str(), target.campus().as_str(), &row.1)?;
            Ok(StoredSection {
                key: SectionKey::try_new(target.term().as_str(), target.campus().as_str(), &row.0)?,
                variant_key: CourseVariantKey::try_new(group, &row.2)?,
                section_number: row.3,
                catalog_status: row.4,
                section_course_type: row.5,
                delivery_modality: row.6,
                synchronicity: row.7,
                canonical_facts: decode_facts(Cow::Owned(row.8))?,
                canonical_sha256: row.9,
            })
        })
        .collect::<StorageResult<Vec<_>>>()?;

    let mut occurrence_statement = connection.prepare_cached(
        "SELECT section_index, occurrence_key, ordinal, weekday, start_minute, end_minute,
                time_knowledge, requiredness, occurrence_kind, modality, synchronicity,
                evidence, normalization_reason, raw_sha256, content_version,
                location, building, room, canonical_facts_json
         FROM catalog_occurrences WHERE target_id = ?1
         ORDER BY section_index, occurrence_key",
    )?;
    let mut rows = occurrence_statement.query([&target_id])?;
    let mut occurrences = Vec::new();
    while let Some(row) = rows.next()? {
        validate_occurrence_metadata(row, content_version)?;
        occurrences.push(StoredOccurrence {
            section_key: SectionKey::try_new(
                target.term().as_str(),
                target.campus().as_str(),
                row_text(row, 0)?,
            )?,
            occurrence_key: row.get(1)?,
            ordinal: row.get(2)?,
            weekday: row.get(3)?,
            start_minute: row.get(4)?,
            end_minute: row.get(5)?,
            time_knowledge: row.get(6)?,
            requiredness: row.get(7)?,
            occurrence_kind: row.get(8)?,
            modality: row.get(9)?,
            synchronicity: row.get(10)?,
            evidence: row.get(11)?,
            normalization_reason: row.get(12)?,
            raw_sha256: row.get(13)?,
            location: row.get(15)?,
            building: row.get(16)?,
            room: row.get(17)?,
            canonical_facts: decode_facts(Cow::Borrowed(row_text(row, 18)?))?,
        });
    }

    let mut provenance_statement = connection.prepare_cached(
        "SELECT entity_kind, entity_key, field_name, source_sha256, source_ordinal,
                detail_json, content_version
         FROM catalog_provenance WHERE target_id = ?1
         ORDER BY entity_kind, entity_key, field_name, source_ordinal",
    )?;
    let provenance = provenance_statement
        .query_map([&target_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?
        .map(|row| {
            let row = row?;
            require_published_version("provenance", row.6, content_version)?;
            stored_sha256("catalog_provenance", "source_sha256", &row.3)?;
            Ok(StoredProvenance {
                entity_kind: parse_provenance_kind(&row.0)?,
                entity_key: row.1,
                field_name: row.2,
                source_sha256: row.3,
                source_ordinal: u32::try_from(row.4)
                    .map_err(|_| StorageError::StoredIntegerOutOfRange)?,
                detail: serde_json::from_str(&row.5)?,
            })
        })
        .collect::<StorageResult<Vec<_>>>()?;

    let snapshot = CatalogSnapshot {
        course_groups,
        course_variants,
        sections,
        occurrences,
        provenance,
    };
    validate_loaded_catalog_ownership(&snapshot)?;
    Ok(snapshot)
}

#[derive(Default)]
pub(super) struct CatalogEntityKeys {
    groups: BTreeSet<String>,
    variants: BTreeSet<String>,
    sections: BTreeSet<String>,
    occurrences: BTreeSet<String>,
}

fn group_entity_key(group: &CourseGroupKey) -> String {
    format!(
        "{}/{}/{}",
        group.term(),
        group.campus(),
        group.course_string()
    )
}

fn variant_entity_key(variant: &CourseVariantKey) -> String {
    format!(
        "{}/{}",
        group_entity_key(variant.group()),
        variant.fingerprint()
    )
}

impl CatalogEntityKeys {
    pub(super) fn add_group(&mut self, group: &CourseGroupKey) {
        self.groups.insert(group_entity_key(group));
    }

    pub(super) fn add_variant(&mut self, variant: &CourseVariantKey) -> StorageResult<()> {
        let group = group_entity_key(variant.group());
        if !self.groups.contains(&group) {
            return Err(StorageError::OrphanedStoredEntity {
                entity_kind: "course variant",
            });
        }
        self.variants
            .insert(format!("{group}/{}", variant.fingerprint()));
        Ok(())
    }

    pub(super) fn add_section(
        &mut self,
        section: &SectionKey,
        variant: &CourseVariantKey,
    ) -> StorageResult<()> {
        if !self.variants.contains(&variant_entity_key(variant)) {
            return Err(StorageError::OrphanedStoredEntity {
                entity_kind: "section",
            });
        }
        self.sections.insert(section.to_string());
        Ok(())
    }

    pub(super) fn add_occurrence(
        &mut self,
        section: &SectionKey,
        occurrence: &str,
    ) -> StorageResult<()> {
        let section = section.to_string();
        if !self.sections.contains(&section) {
            return Err(StorageError::OrphanedStoredEntity {
                entity_kind: "occurrence",
            });
        }
        self.occurrences.insert(format!("{section}/{occurrence}"));
        Ok(())
    }

    pub(super) fn require_provenance_owner(
        &self,
        kind: ProvenanceEntityKind,
        key: &str,
    ) -> StorageResult<()> {
        let owners = match kind {
            ProvenanceEntityKind::CourseGroup => &self.groups,
            ProvenanceEntityKind::CourseVariant => &self.variants,
            ProvenanceEntityKind::Section => &self.sections,
            ProvenanceEntityKind::Occurrence => &self.occurrences,
        };
        if !owners.contains(key) {
            return Err(StorageError::OrphanedStoredEntity {
                entity_kind: "provenance",
            });
        }
        Ok(())
    }

    pub(super) fn counts(&self) -> CatalogCounts {
        CatalogCounts {
            course_groups: self.groups.len() as u64,
            course_variants: self.variants.len() as u64,
            sections: self.sections.len() as u64,
            occurrences: self.occurrences.len() as u64,
        }
    }
}

fn validate_loaded_catalog_ownership<F>(snapshot: &CatalogSnapshot<F>) -> StorageResult<()> {
    let mut keys = CatalogEntityKeys::default();
    for group in &snapshot.course_groups {
        keys.add_group(&group.key);
    }
    for variant in &snapshot.course_variants {
        keys.add_variant(&variant.key)?;
    }
    for section in &snapshot.sections {
        keys.add_section(&section.key, &section.variant_key)?;
    }
    for occurrence in &snapshot.occurrences {
        keys.add_occurrence(&occurrence.section_key, &occurrence.occurrence_key)?;
    }
    for provenance in &snapshot.provenance {
        keys.require_provenance_owner(provenance.entity_kind, &provenance.entity_key)?;
    }
    Ok(())
}

fn prepare_catalog_refresh(
    mut command: CatalogRefreshCommand,
) -> StorageResult<PreparedCatalogRefresh> {
    validate_timestamp("started_at", &command.started_at)?;
    validate_timestamp("completed_at", &command.completed_at)?;
    validate_timestamp_order(&command.started_at, &command.completed_at)?;
    validate_sha256("source_content_sha256", &command.source_content_sha256)?;
    validate_sha256("semantic_content_sha256", &command.semantic_content_sha256)?;
    u64_to_i64(command.source_bytes)?;
    if let Some(payload) = &command.raw_payload {
        validate_sha256("raw_payload.sha256", &payload.sha256)?;
        if payload.sha256 != command.source_content_sha256
            || sha256_hex(&payload.bytes) != payload.sha256
            || payload.bytes.len() as u64 != command.source_bytes
        {
            return Err(StorageError::InvalidCommand {
                field: "raw_payload",
                reason: "payload byte count and SHA-256 must match the source metadata",
            });
        }
    }
    canonicalize_and_validate_snapshot(&command.target, &mut command.snapshot)?;
    let recomputed = catalog_content_sha256_v1(&command.target, &command.snapshot)?;
    if recomputed != command.semantic_content_sha256 {
        return Err(StorageError::InvalidCommand {
            field: "semantic_content_sha256",
            reason: "does not match the catalog-content-v1 projection",
        });
    }
    Ok(PreparedCatalogRefresh {
        semantic_sha256: command.semantic_content_sha256.clone(),
        command,
    })
}

pub fn catalog_content_sha256_v1(
    target: &TermCampusKey,
    snapshot: &CatalogSnapshot,
) -> StorageResult<String> {
    snapshot_content_sha256(target, snapshot)
}

fn snapshot_content_sha256<F>(
    target: &TermCampusKey,
    snapshot: &CatalogSnapshot<F>,
) -> StorageResult<String> {
    catalog_rows_sha256_v1(
        target,
        snapshot.course_groups.iter().map(|group| &group.key),
        snapshot
            .course_variants
            .iter()
            .map(|variant| (&variant.key, variant.canonical_sha256.as_str())),
        snapshot.sections.iter().map(|section| {
            (
                &section.variant_key,
                &section.key,
                section.canonical_sha256.as_str(),
            )
        }),
    )
}

pub(super) fn catalog_rows_sha256_v1<'a>(
    target: &TermCampusKey,
    groups: impl Iterator<Item = &'a CourseGroupKey>,
    variants: impl Iterator<Item = (&'a CourseVariantKey, &'a str)>,
    sections: impl Iterator<Item = (&'a CourseVariantKey, &'a SectionKey, &'a str)>,
) -> StorageResult<String> {
    let mut variants_by_group = BTreeMap::new();
    for (variant, hash) in variants {
        variants_by_group
            .entry(variant.group())
            .or_insert_with(Vec::new)
            .push((variant, hash));
    }
    for variants in variants_by_group.values_mut() {
        variants.sort_by_key(|(key, _)| *key);
    }
    let mut sections_by_variant = BTreeMap::new();
    for (variant, section, hash) in sections {
        sections_by_variant
            .entry(variant)
            .or_insert_with(Vec::new)
            .push((section, hash));
    }
    for sections in sections_by_variant.values_mut() {
        sections.sort_by_key(|(key, _)| *key);
    }

    let mut group_rows = groups.collect::<Vec<_>>();
    group_rows.sort();
    let groups = group_rows
        .into_iter()
        .map(|group| {
            let variants = variants_by_group
                .get(group)
                .into_iter()
                .flatten()
                .map(|(variant, variant_hash)| {
                    let sections = sections_by_variant
                        .get(variant)
                        .into_iter()
                        .flatten()
                        .map(|(section, section_hash)| {
                            serde_json::json!({
                                "term": section.term().as_str(),
                                "campus": section.campus().as_str(),
                                "index": section.index().as_str(),
                                "semanticHash": section_hash,
                            })
                        })
                        .collect::<Vec<_>>();
                    serde_json::json!({
                        "fingerprint": variant.fingerprint().as_str(),
                        "canonicalHash": variant_hash,
                        "sections": sections,
                    })
                })
                .collect::<Vec<_>>();
            serde_json::json!({
                "courseString": group.course_string().as_str(),
                "variants": variants,
            })
        })
        .collect::<Vec<_>>();
    let value = serde_json::json!({
        "schema": "catalog-content-v1",
        "target": {
            "term": target.term().as_str(),
            "campus": target.campus().as_str(),
        },
        "groups": groups,
    });
    let canonical_json = serde_json::to_vec(&value)?;
    let mut preimage =
        Vec::with_capacity(CATALOG_TARGET_CONTENT_PREIMAGE_V1.len() + canonical_json.len());
    preimage.extend_from_slice(CATALOG_TARGET_CONTENT_PREIMAGE_V1);
    preimage.extend_from_slice(&canonical_json);
    Ok(sha256_hex(&preimage))
}

const CATALOG_TARGET_CONTENT_PREIMAGE_V1: &[u8] = b"bcsp-catalog/target-content/v1\0";

const TIME_KNOWLEDGE_WIRE_VALUES: &[&str] = &[
    "MISSING",
    "EXPLICIT_NULL",
    "EMPTY",
    "PARTIAL",
    "INVALID",
    "KNOWN",
];
const REQUIREDNESS_WIRE_VALUES: &[&str] = &["REQUIRED", "OPTIONAL", "UNKNOWN_REQUIREDNESS"];
const OCCURRENCE_KIND_WIRE_VALUES: &[&str] = &["SCHEDULED", "BY_ARRANGEMENT", "UNSPECIFIED"];
const OCCURRENCE_EVIDENCE_WIRE_VALUES: &[&str] = &["NONE", "PHYSICAL", "REMOTE"];
const MODALITY_WIRE_VALUES: &[&str] = &[
    "ON_CAMPUS_OR_IN_PERSON",
    "HYBRID",
    "ONLINE",
    "OTHER",
    "UNKNOWN",
    "UNKNOWN_CONFLICT",
];
const SYNCHRONICITY_WIRE_VALUES: &[&str] = &[
    "SYNC",
    "ASYNC",
    "UNSPECIFIED",
    "UNKNOWN",
    "MIXED",
    "BY_ARRANGEMENT",
];

fn validate_wire_token(field: &'static str, value: &str, allowed: &[&str]) -> StorageResult<()> {
    if !allowed.contains(&value) {
        return Err(StorageError::InvalidCommand {
            field,
            reason: "must be an exact shared-contract wire value",
        });
    }
    Ok(())
}

fn validate_occurrence_time_projection(
    time_knowledge: &str,
    start_minute: Option<u16>,
    end_minute: Option<u16>,
) -> StorageResult<()> {
    match (time_knowledge, start_minute, end_minute) {
        ("KNOWN", Some(start), Some(end)) if start < 1_440 && end <= 1_440 && end > start => Ok(()),
        ("KNOWN", _, _) => Err(StorageError::InvalidCommand {
            field: "occurrence.time_knowledge",
            reason: "KNOWN requires an ordered projected minute range within one day",
        }),
        (_, None, None) => Ok(()),
        _ => Err(StorageError::InvalidCommand {
            field: "occurrence.time_knowledge",
            reason: "non-KNOWN time states must not expose minute projections",
        }),
    }
}

fn canonicalize_and_validate_snapshot(
    target: &TermCampusKey,
    snapshot: &mut CatalogSnapshot,
) -> StorageResult<()> {
    snapshot
        .course_groups
        .sort_by(|left, right| left.key.cmp(&right.key));
    snapshot
        .course_variants
        .sort_by(|left, right| left.key.cmp(&right.key));
    snapshot
        .sections
        .sort_by(|left, right| left.key.cmp(&right.key));
    snapshot.occurrences.sort_by(|left, right| {
        (&left.section_key, &left.occurrence_key).cmp(&(&right.section_key, &right.occurrence_key))
    });
    snapshot.provenance.sort_by(|left, right| {
        (
            left.entity_kind,
            &left.entity_key,
            &left.field_name,
            left.source_ordinal,
        )
            .cmp(&(
                right.entity_kind,
                &right.entity_key,
                &right.field_name,
                right.source_ordinal,
            ))
    });

    let mut group_keys = BTreeSet::new();
    for group in &snapshot.course_groups {
        validate_group_target(target, &group.key)?;
        serde_json::to_string(&group.canonical_facts)?;
        if !group_keys.insert(group.key.clone()) {
            return Err(duplicate_error("course_groups"));
        }
    }

    let mut variant_keys = BTreeSet::new();
    for variant in &snapshot.course_variants {
        validate_group_target(target, variant.key.group())?;
        if !group_keys.contains(variant.key.group()) {
            return Err(orphan_error("course_variants"));
        }
        validate_sha256("variant.canonical_sha256", &variant.canonical_sha256)?;
        validate_optional_text("subject_code", variant.subject_code.as_deref(), 128)?;
        validate_optional_text("course_number", variant.course_number.as_deref(), 128)?;
        validate_optional_text("title", variant.title.as_deref(), 4096)?;
        validate_optional_text("description", variant.description.as_deref(), 65_536)?;
        validate_text(
            "variant.search_document",
            &variant.search_document,
            262_144,
            true,
        )?;
        serde_json::to_string(&variant.canonical_facts)?;
        if variant.raw_multiplicity == 0 {
            return Err(StorageError::InvalidCommand {
                field: "variant.raw_multiplicity",
                reason: "must be at least one",
            });
        }
        if !variant_keys.insert(variant.key.clone()) {
            return Err(duplicate_error("course_variants"));
        }
    }

    let mut section_keys = BTreeSet::new();
    for section in &snapshot.sections {
        validate_section_target(target, &section.key)?;
        validate_group_target(target, section.variant_key.group())?;
        if !variant_keys.contains(&section.variant_key) {
            return Err(orphan_error("sections"));
        }
        validate_wire_token(
            "section.delivery_modality",
            &section.delivery_modality,
            MODALITY_WIRE_VALUES,
        )?;
        validate_wire_token(
            "section.synchronicity",
            &section.synchronicity,
            SYNCHRONICITY_WIRE_VALUES,
        )?;
        validate_sha256("section.canonical_sha256", &section.canonical_sha256)?;
        serde_json::to_string(&section.canonical_facts)?;
        if !section_keys.insert(section.key.clone()) {
            return Err(duplicate_error("sections"));
        }
    }

    let mut occurrence_keys = BTreeSet::new();
    for occurrence in &snapshot.occurrences {
        validate_section_target(target, &occurrence.section_key)?;
        if !section_keys.contains(&occurrence.section_key) {
            return Err(orphan_error("occurrences"));
        }
        validate_identifier("occurrence_key", &occurrence.occurrence_key, 256)?;
        validate_sha256("occurrence.raw_sha256", &occurrence.raw_sha256)?;
        validate_wire_token(
            "occurrence.time_knowledge",
            &occurrence.time_knowledge,
            TIME_KNOWLEDGE_WIRE_VALUES,
        )?;
        validate_wire_token(
            "occurrence.requiredness",
            &occurrence.requiredness,
            REQUIREDNESS_WIRE_VALUES,
        )?;
        validate_wire_token(
            "occurrence.occurrence_kind",
            &occurrence.occurrence_kind,
            OCCURRENCE_KIND_WIRE_VALUES,
        )?;
        validate_wire_token(
            "occurrence.evidence",
            &occurrence.evidence,
            OCCURRENCE_EVIDENCE_WIRE_VALUES,
        )?;
        validate_safe_code(
            "occurrence.normalization_reason",
            &occurrence.normalization_reason,
        )?;
        validate_wire_token(
            "occurrence.modality",
            &occurrence.modality,
            MODALITY_WIRE_VALUES,
        )?;
        validate_wire_token(
            "occurrence.synchronicity",
            &occurrence.synchronicity,
            SYNCHRONICITY_WIRE_VALUES,
        )?;
        validate_occurrence_time_projection(
            &occurrence.time_knowledge,
            occurrence.start_minute,
            occurrence.end_minute,
        )?;
        serde_json::to_string(&occurrence.canonical_facts)?;
        let key = (
            occurrence.section_key.clone(),
            occurrence.occurrence_key.clone(),
        );
        if !occurrence_keys.insert(key) {
            return Err(duplicate_error("occurrences"));
        }
    }

    let mut provenance_keys = BTreeSet::new();
    for provenance in &snapshot.provenance {
        validate_identifier("provenance.entity_key", &provenance.entity_key, 512)?;
        validate_identifier("provenance.field_name", &provenance.field_name, 256)?;
        validate_sha256("provenance.source_sha256", &provenance.source_sha256)?;
        serde_json::to_string(&provenance.detail)?;
        let key = (
            provenance.entity_kind,
            provenance.entity_key.clone(),
            provenance.field_name.clone(),
            provenance.source_ordinal,
        );
        if !provenance_keys.insert(key) {
            return Err(duplicate_error("provenance"));
        }
    }
    Ok(())
}

fn stage_prepared_catalog_refresh(
    transaction: &Transaction<'_>,
    prepared: &PreparedCatalogRefresh,
) -> StorageResult<()> {
    let command = &prepared.command;
    let observation_id = command.observation_id.to_string();
    let target_id = target_id(&command.target);
    let counts = command.snapshot.counts();
    let persisted_started_at = transaction
        .query_row(
            "SELECT started_at FROM catalog_refresh_observations
             WHERE observation_id = ?1 AND target_id = ?2 AND status = 'STARTED'",
            params![observation_id, target_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or(StorageError::ObservationNotStarted(command.observation_id))?;
    validate_timestamp_order(&persisted_started_at, &command.completed_at)?;
    clear_staging(transaction, command.observation_id)?;
    let updated = transaction.execute(
        "UPDATE catalog_refresh_observations
         SET status = 'STAGED', completed_at = ?2,
             source_content_sha256 = ?3, semantic_sha256 = ?4, source_bytes = ?5,
             group_count = ?6, variant_count = ?7, section_count = ?8,
             occurrence_count = ?9, changed = NULL, resulting_content_version = NULL,
             retained_observation_id = NULL, error_stage = NULL, error_code = NULL,
             diagnostic_token = NULL
         WHERE observation_id = ?1 AND target_id = ?10 AND status = 'STARTED'",
        params![
            observation_id,
            command.completed_at,
            command.source_content_sha256,
            prepared.semantic_sha256,
            u64_to_i64(command.source_bytes)?,
            u64_to_i64(counts.course_groups)?,
            u64_to_i64(counts.course_variants)?,
            u64_to_i64(counts.sections)?,
            u64_to_i64(counts.occurrences)?,
            target_id,
        ],
    )?;
    if updated != 1 {
        return Err(StorageError::ObservationNotStarted(command.observation_id));
    }

    if let Some(payload) = &command.raw_payload {
        transaction.execute(
            "INSERT INTO catalog_staging_payloads
                (observation_id, target_id, sha256, byte_count, encoded_body)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                observation_id,
                target_id,
                payload.sha256,
                u64_to_i64(payload.bytes.len() as u64)?,
                payload.bytes,
            ],
        )?;
    }

    for group in &command.snapshot.course_groups {
        let canonical_facts_json = serde_json::to_string(&group.canonical_facts)?;
        transaction.execute(
            "INSERT INTO catalog_staging_course_groups
                (observation_id, target_id, course_string, canonical_facts_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                observation_id,
                target_id,
                group.key.course_string().as_str(),
                canonical_facts_json,
            ],
        )?;
    }
    for variant in &command.snapshot.course_variants {
        let canonical_facts_json = serde_json::to_string(&variant.canonical_facts)?;
        transaction.execute(
            "INSERT INTO catalog_staging_course_variants
                (observation_id, target_id, course_string, fingerprint,
                 subject_code, course_number, title, description, credits_summary,
                 supplement, search_document, canonical_sha256, raw_multiplicity,
                 canonical_facts_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                observation_id,
                target_id,
                variant.key.group().course_string().as_str(),
                variant.key.fingerprint().as_str(),
                &variant.subject_code,
                &variant.course_number,
                &variant.title,
                &variant.description,
                &variant.credits_summary,
                &variant.supplement,
                &variant.search_document,
                &variant.canonical_sha256,
                i64::from(variant.raw_multiplicity),
                canonical_facts_json,
            ],
        )?;
    }
    for section in &command.snapshot.sections {
        let canonical_facts_json = serde_json::to_string(&section.canonical_facts)?;
        transaction.execute(
            "INSERT INTO catalog_staging_sections
                (observation_id, target_id, section_index, course_string, fingerprint,
                 section_number, catalog_status, section_course_type, delivery_modality,
                 synchronicity, canonical_facts_json, canonical_sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                observation_id,
                target_id,
                section.key.index().as_str(),
                section.variant_key.group().course_string().as_str(),
                section.variant_key.fingerprint().as_str(),
                &section.section_number,
                &section.catalog_status,
                &section.section_course_type,
                &section.delivery_modality,
                &section.synchronicity,
                canonical_facts_json,
                &section.canonical_sha256,
            ],
        )?;
    }
    for occurrence in &command.snapshot.occurrences {
        let canonical_facts_json = serde_json::to_string(&occurrence.canonical_facts)?;
        transaction.execute(
            "INSERT INTO catalog_staging_occurrences
                (observation_id, target_id, section_index, occurrence_key, ordinal,
                 weekday, start_minute, end_minute, time_knowledge, requiredness,
                 occurrence_kind, modality, synchronicity, evidence, normalization_reason,
                 location, building, room, raw_sha256, canonical_facts_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                     ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![
                observation_id,
                target_id,
                occurrence.section_key.index().as_str(),
                &occurrence.occurrence_key,
                i64::from(occurrence.ordinal),
                &occurrence.weekday,
                occurrence.start_minute.map(i64::from),
                occurrence.end_minute.map(i64::from),
                &occurrence.time_knowledge,
                &occurrence.requiredness,
                &occurrence.occurrence_kind,
                &occurrence.modality,
                &occurrence.synchronicity,
                &occurrence.evidence,
                &occurrence.normalization_reason,
                &occurrence.location,
                &occurrence.building,
                &occurrence.room,
                &occurrence.raw_sha256,
                canonical_facts_json,
            ],
        )?;
    }
    for provenance in &command.snapshot.provenance {
        let detail_json = serde_json::to_string(&provenance.detail)?;
        transaction.execute(
            "INSERT INTO catalog_staging_provenance
                (observation_id, target_id, entity_kind, entity_key, field_name,
                 source_sha256, source_ordinal, detail_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                observation_id,
                target_id,
                provenance.entity_kind.as_str(),
                &provenance.entity_key,
                &provenance.field_name,
                &provenance.source_sha256,
                i64::from(provenance.source_ordinal),
                detail_json,
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn publish_staged_in_transaction(
    transaction: &Transaction<'_>,
    observation_id: TraceId,
    empty_decision: EmptySnapshotDecision,
    derivation_version: u32,
) -> StorageResult<PublishOutcome> {
    publish_staged(
        transaction,
        observation_id,
        empty_decision,
        derivation_version,
        PublishFaultPoint::None,
    )
}

fn publish_staged(
    transaction: &Transaction<'_>,
    observation_id: TraceId,
    empty_decision: EmptySnapshotDecision,
    derivation_version: u32,
    fault: PublishFaultPoint,
) -> StorageResult<PublishOutcome> {
    validate_derivation_version(derivation_version)?;
    let observation_id_text = observation_id.to_string();
    let metadata = load_staged_metadata(transaction, observation_id)?;
    let target_row = transaction.query_row(
        "SELECT current_content_version, accepted_semantic_hash,
                group_count, variant_count, section_count, occurrence_count,
                last_published_observation_id
         FROM catalog_targets WHERE target_id = ?1",
        [&metadata.target_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        },
    )?;
    let current_version = i64_to_u64(target_row.0)?;
    let retained_counts = CatalogCounts {
        course_groups: i64_to_u64(target_row.2)?,
        course_variants: i64_to_u64(target_row.3)?,
        sections: i64_to_u64(target_row.4)?,
        occurrences: i64_to_u64(target_row.5)?,
    };
    let incoming_empty = metadata.counts == CatalogCounts::default();
    let baseline_nonempty = retained_counts != CatalogCounts::default();

    if incoming_empty && current_version > 0 && baseline_nonempty {
        transaction.execute(
            "UPDATE catalog_refresh_observations
             SET status = 'EMPTY_SUSPECT_RETAINED', changed = 0,
                 resulting_content_version = ?2, retained_observation_id = ?3
             WHERE observation_id = ?1",
            params![
                observation_id_text,
                u64_to_i64(current_version)?,
                target_row.6
            ],
        )?;
        transaction.execute(
            "UPDATE catalog_targets
             SET updated_at = ?2, last_success_observation_id = ?1,
                 pending_empty_observation_id = ?1
             WHERE target_id = ?3",
            params![
                observation_id_text,
                metadata.completed_at,
                metadata.target_id
            ],
        )?;
        clear_staging(transaction, observation_id)?;
        return Ok(PublishOutcome::SuspectEmptyRetained {
            content_version: current_version,
            retained_observation_id: parse_optional_stored_trace_id(
                "catalog_targets",
                "last_published_observation_id",
                target_row.6,
            )?,
            retained_counts,
        });
    }

    if !incoming_empty && empty_decision != EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty {
        return Err(StorageError::InvalidCommand {
            field: "empty_decision",
            reason: "non-empty snapshots require the non-empty publication decision",
        });
    }

    let changed =
        current_version == 0 || target_row.1.as_deref() != Some(metadata.semantic_sha256.as_str());
    let initial_selector_membership_requested = incoming_empty
        && current_version == 0
        && empty_decision
            == EmptySnapshotDecision::AcceptInitialSelectorConfirmedEmpty(
                crate::InitialEmptyProof::CurrentSelectorMembership,
            );
    let initial_valid_empty = initial_selector_membership_requested
        && current_selector_contains_target(transaction, &metadata.target_id)?;
    if incoming_empty && current_version == 0 && !initial_valid_empty {
        return Err(StorageError::InvalidCommand {
            field: "empty_decision",
            reason: "a first valid empty requires current persisted selector membership",
        });
    }
    if incoming_empty
        && current_version > 0
        && !baseline_nonempty
        && empty_decision != EmptySnapshotDecision::AcceptNonEmptyOrUnchangedEmpty
    {
        return Err(StorageError::InvalidCommand {
            field: "empty_decision",
            reason: "an established empty target accepts only an unchanged empty decision",
        });
    }
    if incoming_empty && current_version > 0 && changed {
        return Err(StorageError::InvalidCommand {
            field: "empty_decision",
            reason: "an established empty target accepts only an unchanged empty snapshot",
        });
    }
    if !changed {
        write_checkpoint(transaction, observation_id, &metadata, current_version)?;
        transaction.execute(
            "UPDATE catalog_refresh_observations
             SET status = 'APPLIED_UNCHANGED', changed = 0,
                 resulting_content_version = ?2
             WHERE observation_id = ?1",
            params![observation_id_text, u64_to_i64(current_version)?],
        )?;
        update_target_after_publish(transaction, observation_id, &metadata, current_version)?;
        clear_staging(transaction, observation_id)?;
        return Ok(PublishOutcome::AppliedUnchanged {
            content_version: current_version,
            counts: metadata.counts,
        });
    }

    let next_version = current_version
        .checked_add(1)
        .ok_or(StorageError::StoredIntegerOutOfRange)?;
    transaction.execute(
        "DELETE FROM catalog_course_fts WHERE target_id = ?1",
        [&metadata.target_id],
    )?;
    transaction.execute(
        "DELETE FROM catalog_provenance WHERE target_id = ?1",
        [&metadata.target_id],
    )?;
    transaction.execute(
        "DELETE FROM catalog_course_groups WHERE target_id = ?1",
        [&metadata.target_id],
    )?;
    if fault == PublishFaultPoint::AfterServingDelete {
        return Err(StorageError::InjectedFault("AFTER_SERVING_DELETE"));
    }
    insert_serving_rows(transaction, observation_id, next_version)?;
    verify_fts_integrity(transaction, &metadata.target_id)?;
    write_checkpoint(transaction, observation_id, &metadata, next_version)?;
    transaction.execute(
        "UPDATE catalog_refresh_observations
         SET status = ?3, changed = 1,
             resulting_content_version = ?2
         WHERE observation_id = ?1",
        params![
            observation_id_text,
            u64_to_i64(next_version)?,
            if initial_valid_empty {
                "EMPTY_VALID_INITIAL"
            } else {
                "APPLIED_CHANGED"
            },
        ],
    )?;
    update_target_after_publish(transaction, observation_id, &metadata, next_version)?;
    // The serving rows were just replaced by rows derived under
    // `derivation_version`; the unchanged branch above deliberately leaves
    // the stamp alone because it leaves the rows alone.
    stamp_derivation_state(
        transaction,
        &metadata.target_id,
        derivation_version,
        &metadata.completed_at,
        Some(&observation_id_text),
    )?;
    clear_staging(transaction, observation_id)?;
    if fault == PublishFaultPoint::BeforeCommit {
        return Err(StorageError::InjectedFault("BEFORE_COMMIT"));
    }
    if initial_valid_empty {
        Ok(PublishOutcome::InitialValidEmpty {
            content_version: next_version,
        })
    } else {
        Ok(PublishOutcome::AppliedChanged {
            content_version: next_version,
            counts: metadata.counts,
        })
    }
}

fn current_selector_contains_target(
    transaction: &Transaction<'_>,
    target_id: &str,
) -> StorageResult<bool> {
    transaction
        .query_row(
            "SELECT EXISTS(
                 SELECT 1
                 FROM catalog_targets t
                 JOIN catalog_campuses c
                   ON c.term_id = t.term_id AND c.campus_code = t.campus_code
                 JOIN catalog_discovery_source_versions s
                   ON s.source_version_id = c.source_version_id
                 WHERE t.target_id = ?1 AND s.source_kind = 'SELECTOR'
             )",
            [target_id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(Into::into)
}

fn load_staged_metadata(
    transaction: &Transaction<'_>,
    observation_id: TraceId,
) -> StorageResult<StagedMetadata> {
    let observation_id_text = observation_id.to_string();
    let row = transaction
        .query_row(
            "SELECT target_id, semantic_sha256, completed_at,
                    group_count, variant_count, section_count, occurrence_count
             FROM catalog_refresh_observations
             WHERE observation_id = ?1 AND status = 'STAGED'",
            [&observation_id_text],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()?
        .ok_or(StorageError::ObservationNotStaged(observation_id))?;
    Ok(StagedMetadata {
        target_id: row.0,
        semantic_sha256: row.1,
        completed_at: row.2,
        counts: CatalogCounts {
            course_groups: i64_to_u64(row.3)?,
            course_variants: i64_to_u64(row.4)?,
            sections: i64_to_u64(row.5)?,
            occurrences: i64_to_u64(row.6)?,
        },
    })
}

fn insert_serving_rows(
    transaction: &Transaction<'_>,
    observation_id: TraceId,
    content_version: u64,
) -> StorageResult<()> {
    let observation_id = observation_id.to_string();
    let version = u64_to_i64(content_version)?;
    transaction.execute(
        "INSERT INTO catalog_course_groups
            (target_id, course_string, canonical_facts_json, content_version)
         SELECT target_id, course_string, canonical_facts_json, ?2
         FROM catalog_staging_course_groups WHERE observation_id = ?1",
        params![observation_id, version],
    )?;
    transaction.execute(
        "INSERT INTO catalog_course_variants
            (target_id, course_string, fingerprint, subject_code, course_number,
             title, description, credits_summary, supplement, search_document,
             canonical_sha256, raw_multiplicity, canonical_facts_json, content_version)
         SELECT target_id, course_string, fingerprint, subject_code, course_number,
                title, description, credits_summary, supplement, search_document,
                canonical_sha256, raw_multiplicity, canonical_facts_json, ?2
         FROM catalog_staging_course_variants WHERE observation_id = ?1",
        params![observation_id, version],
    )?;
    transaction.execute(
        "INSERT INTO catalog_sections
            (target_id, section_index, course_string, fingerprint, section_number,
             catalog_status, section_course_type, delivery_modality, synchronicity,
             canonical_facts_json, canonical_sha256, content_version)
         SELECT target_id, section_index, course_string, fingerprint, section_number,
                catalog_status, section_course_type, delivery_modality, synchronicity,
                canonical_facts_json, canonical_sha256, ?2
         FROM catalog_staging_sections WHERE observation_id = ?1",
        params![observation_id, version],
    )?;
    transaction.execute(
        "INSERT INTO catalog_occurrences
            (target_id, section_index, occurrence_key, ordinal, weekday, start_minute,
             end_minute, time_knowledge, requiredness, occurrence_kind, modality,
             synchronicity, evidence, normalization_reason, location, building, room,
             raw_sha256, canonical_facts_json, content_version)
         SELECT target_id, section_index, occurrence_key, ordinal, weekday, start_minute,
                end_minute, time_knowledge, requiredness, occurrence_kind, modality,
                synchronicity, evidence, normalization_reason, location, building, room,
                raw_sha256, canonical_facts_json, ?2
         FROM catalog_staging_occurrences WHERE observation_id = ?1",
        params![observation_id, version],
    )?;
    transaction.execute(
        "INSERT INTO catalog_provenance
            (target_id, entity_kind, entity_key, field_name, source_sha256,
             source_ordinal, detail_json, content_version)
         SELECT target_id, entity_kind, entity_key, field_name, source_sha256,
                source_ordinal, detail_json, ?2
         FROM catalog_staging_provenance WHERE observation_id = ?1",
        params![observation_id, version],
    )?;
    transaction.execute(
        "INSERT INTO catalog_course_fts
            (target_id, course_string, fingerprint, content_version, document)
         SELECT target_id, course_string, fingerprint, ?2, search_document
         FROM catalog_staging_course_variants WHERE observation_id = ?1",
        params![observation_id, version],
    )?;
    Ok(())
}

fn write_checkpoint(
    transaction: &Transaction<'_>,
    observation_id: TraceId,
    metadata: &StagedMetadata,
    content_version: u64,
) -> StorageResult<()> {
    let observation_id = observation_id.to_string();
    transaction.execute(
        "INSERT INTO catalog_refresh_checkpoints
            (target_id, content_version, semantic_sha256, observation_id, accepted_at,
             group_count, variant_count, section_count, occurrence_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(target_id) DO UPDATE SET
             content_version = excluded.content_version,
             semantic_sha256 = excluded.semantic_sha256,
             observation_id = excluded.observation_id,
             accepted_at = excluded.accepted_at,
             group_count = excluded.group_count,
             variant_count = excluded.variant_count,
             section_count = excluded.section_count,
             occurrence_count = excluded.occurrence_count",
        params![
            metadata.target_id,
            u64_to_i64(content_version)?,
            metadata.semantic_sha256,
            observation_id,
            metadata.completed_at,
            u64_to_i64(metadata.counts.course_groups)?,
            u64_to_i64(metadata.counts.course_variants)?,
            u64_to_i64(metadata.counts.sections)?,
            u64_to_i64(metadata.counts.occurrences)?,
        ],
    )?;
    Ok(())
}

fn update_target_after_publish(
    transaction: &Transaction<'_>,
    observation_id: TraceId,
    metadata: &StagedMetadata,
    content_version: u64,
) -> StorageResult<()> {
    let observation_id = observation_id.to_string();
    transaction.execute(
        "UPDATE catalog_targets
         SET updated_at = ?2,
             current_content_version = ?3,
             accepted_semantic_hash = ?4,
             group_count = ?5,
             variant_count = ?6,
             section_count = ?7,
             occurrence_count = ?8,
             last_success_observation_id = ?1,
             last_published_observation_id = ?1,
             last_nonempty_observation_id = CASE WHEN ?5 > 0
                 THEN ?1 ELSE last_nonempty_observation_id END,
             pending_empty_observation_id = NULL
         WHERE target_id = ?9",
        params![
            observation_id,
            metadata.completed_at,
            u64_to_i64(content_version)?,
            metadata.semantic_sha256,
            u64_to_i64(metadata.counts.course_groups)?,
            u64_to_i64(metadata.counts.course_variants)?,
            u64_to_i64(metadata.counts.sections)?,
            u64_to_i64(metadata.counts.occurrences)?,
            metadata.target_id,
        ],
    )?;
    Ok(())
}

const VERIFY_FTS_INTEGRITY_SQL: &str = "WITH target_fts AS MATERIALIZED (
        SELECT target_id, course_string, fingerprint, content_version
        FROM catalog_course_fts
        WHERE target_id = ?1
    )
    SELECT
        abs(
            (SELECT count(*) FROM catalog_course_variants v WHERE v.target_id = ?1)
            - (SELECT count(*) FROM target_fts)
        ),
        (SELECT count(*) FROM target_fts f
         WHERE NOT EXISTS (
            SELECT 1 FROM catalog_course_variants v
            WHERE v.target_id = f.target_id
              AND v.course_string = f.course_string
              AND v.fingerprint = f.fingerprint)),
        (SELECT count(*) FROM (
            SELECT 1 FROM target_fts
            GROUP BY target_id, course_string, fingerprint
            HAVING count(*) > 1)),
        (SELECT count(*) FROM target_fts f
         JOIN catalog_course_variants v
           ON v.target_id = f.target_id
          AND v.course_string = f.course_string
          AND v.fingerprint = f.fingerprint
         WHERE f.content_version != v.content_version)";

fn verify_fts_integrity(transaction: &Transaction<'_>, target_id: &str) -> StorageResult<()> {
    let anomalies = transaction.query_row(VERIFY_FTS_INTEGRITY_SQL, [target_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    if anomalies != (0, 0, 0, 0) {
        return Err(StorageError::InvalidCommand {
            field: "catalog_course_fts",
            reason: "FTS rows do not have one-to-one parity with serving variants",
        });
    }
    Ok(())
}

fn ensure_target(
    transaction: &Transaction<'_>,
    target: &TermCampusKey,
    timestamp: &str,
) -> StorageResult<()> {
    transaction.execute(
        "INSERT INTO catalog_targets
            (target_id, term_id, campus_code, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)
         ON CONFLICT(target_id) DO NOTHING",
        params![
            target_id(target),
            target.term().as_str(),
            target.campus().as_str(),
            timestamp,
        ],
    )?;
    Ok(())
}

fn insert_or_update_started_observation(
    transaction: &Transaction<'_>,
    observation_id: TraceId,
    target: &TermCampusKey,
    started_at: &str,
    source_content_sha256: Option<&str>,
    source_bytes: Option<i64>,
) -> StorageResult<()> {
    let observation_id_text = observation_id.to_string();
    let expected_target_id = target_id(target);
    let existing = transaction
        .query_row(
            "SELECT target_id, status, attempt_sequence, started_at,
                    source_content_sha256, source_bytes
             FROM catalog_refresh_observations
             WHERE observation_id = ?1",
            [&observation_id_text],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            },
        )
        .optional()?;
    match existing {
        None => {
            let updated = transaction.execute(
                "UPDATE catalog_targets
                 SET last_attempt_sequence = last_attempt_sequence + 1,
                     updated_at = ?2, last_attempt_observation_id = ?1
                 WHERE target_id = ?3",
                params![observation_id_text, started_at, expected_target_id],
            )?;
            if updated != 1 {
                return Err(StorageError::ObservationNotFound(observation_id));
            }
            let attempt_sequence = transaction.query_row(
                "SELECT last_attempt_sequence FROM catalog_targets WHERE target_id = ?1",
                [&expected_target_id],
                |row| row.get::<_, i64>(0),
            )?;
            if attempt_sequence <= 0 {
                return Err(StorageError::StoredIntegerOutOfRange);
            }
            transaction.execute(
                "INSERT INTO catalog_refresh_observations
                    (observation_id, target_id, attempt_sequence, started_at, status,
                     source_content_sha256, source_bytes)
                 VALUES (?1, ?2, ?3, ?4, 'STARTED', ?5, ?6)",
                params![
                    observation_id_text,
                    expected_target_id,
                    attempt_sequence,
                    started_at,
                    source_content_sha256,
                    source_bytes,
                ],
            )?;
        }
        Some((
            actual_target_id,
            status,
            attempt_sequence,
            persisted_started_at,
            stored_source_content_sha256,
            stored_source_bytes,
        )) => {
            if actual_target_id != expected_target_id || status != "STARTED" {
                return Err(StorageError::ObservationNotStarted(observation_id));
            }
            if attempt_sequence <= 0 {
                return Err(StorageError::StoredIntegerOutOfRange);
            }
            if persisted_started_at != started_at {
                return Err(StorageError::InvalidCommand {
                    field: "started_at",
                    reason: "must match the timestamp already stored for this observation",
                });
            }
            validate_source_metadata_compatibility(
                stored_source_content_sha256.as_deref(),
                source_content_sha256,
                stored_source_bytes,
                source_bytes,
            )?;
            transaction.execute(
                "UPDATE catalog_refresh_observations
                 SET source_content_sha256 = COALESCE(source_content_sha256, ?2),
                     source_bytes = COALESCE(source_bytes, ?3)
                 WHERE observation_id = ?1",
                params![observation_id_text, source_content_sha256, source_bytes],
            )?;
        }
    }
    Ok(())
}

fn validate_source_metadata_compatibility(
    stored_source_content_sha256: Option<&str>,
    proposed_source_content_sha256: Option<&str>,
    stored_source_bytes: Option<i64>,
    proposed_source_bytes: Option<i64>,
) -> StorageResult<()> {
    if matches!(
        (stored_source_content_sha256, proposed_source_content_sha256),
        (Some(stored), Some(proposed)) if stored != proposed
    ) {
        return Err(StorageError::InvalidCommand {
            field: "source_content_sha256",
            reason: "must match immutable metadata already stored for this observation",
        });
    }
    if matches!(
        (stored_source_bytes, proposed_source_bytes),
        (Some(stored), Some(proposed)) if stored != proposed
    ) {
        return Err(StorageError::InvalidCommand {
            field: "source_bytes",
            reason: "must match immutable metadata already stored for this observation",
        });
    }
    Ok(())
}

fn validate_derivation_version(version: u32) -> StorageResult<()> {
    if version == 0 {
        return Err(StorageError::InvalidCommand {
            field: "derivation_version",
            reason: "must be at least 1",
        });
    }
    Ok(())
}

fn stamp_derivation_state(
    transaction: &Transaction<'_>,
    target_id: &str,
    derivation_version: u32,
    stamped_at: &str,
    stamped_observation_id: Option<&str>,
) -> StorageResult<()> {
    transaction.execute(
        "INSERT INTO catalog_derivation_state
            (target_id, derivation_version, stamped_at, stamped_observation_id)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(target_id) DO UPDATE SET
             derivation_version = excluded.derivation_version,
             stamped_at = excluded.stamped_at,
             stamped_observation_id = excluded.stamped_observation_id",
        params![
            target_id,
            i64::from(derivation_version),
            stamped_at,
            stamped_observation_id,
        ],
    )?;
    Ok(())
}

pub(crate) fn clear_staging(
    transaction: &Transaction<'_>,
    observation_id: TraceId,
) -> StorageResult<()> {
    let observation_id = observation_id.to_string();
    transaction.execute(
        "DELETE FROM catalog_staging_provenance WHERE observation_id = ?1",
        [&observation_id],
    )?;
    transaction.execute(
        "DELETE FROM catalog_staging_course_groups WHERE observation_id = ?1",
        [&observation_id],
    )?;
    transaction.execute(
        "DELETE FROM catalog_staging_payloads WHERE observation_id = ?1",
        [&observation_id],
    )?;
    Ok(())
}

fn recover_interrupted_refreshes(connection: &mut Connection) -> StorageResult<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "UPDATE catalog_discovery_observations
         SET status = 'FAILED',
             completed_at = COALESCE(completed_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
             error_stage = 'TRANSPORT', error_code = 'PROCESS_INTERRUPTED',
             diagnostic_token = NULL
         WHERE status = 'STARTED'",
        [],
    )?;
    transaction.execute(
        "DELETE FROM catalog_staging_provenance
         WHERE observation_id IN (
             SELECT observation_id FROM catalog_refresh_observations
             WHERE status IN ('STARTED', 'STAGED'))",
        [],
    )?;
    transaction.execute(
        "DELETE FROM catalog_staging_course_groups
         WHERE observation_id IN (
             SELECT observation_id FROM catalog_refresh_observations
             WHERE status IN ('STARTED', 'STAGED'))",
        [],
    )?;
    transaction.execute(
        "DELETE FROM catalog_staging_payloads
         WHERE observation_id IN (
             SELECT observation_id FROM catalog_refresh_observations
             WHERE status IN ('STARTED', 'STAGED'))",
        [],
    )?;
    transaction.execute(
        "UPDATE catalog_refresh_observations
         SET status = 'INTERRUPTED',
             completed_at = COALESCE(completed_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
             error_stage = 'PUBLISH', error_code = 'PROCESS_INTERRUPTED',
             diagnostic_token = NULL
         WHERE status IN ('STARTED', 'STAGED')",
        [],
    )?;
    transaction.commit()?;
    Ok(())
}

pub(super) fn target_id(target: &TermCampusKey) -> String {
    format!("{}/{}", target.term(), target.campus())
}

fn target_from_id(value: &str) -> StorageResult<TermCampusKey> {
    let (term, campus) = value
        .split_once('/')
        .ok_or(StorageError::InvalidStoredProjection {
            table: "catalog_targets",
            field: "target_id",
            reason: "must contain term/campus identity",
        })?;
    TermCampusKey::try_new(term, campus).map_err(StorageError::Identity)
}

fn fts5_literal_and_query(tokens: &CourseTextSearchTokens) -> String {
    tokens
        .as_slice()
        .iter()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn validate_group_target(target: &TermCampusKey, group: &CourseGroupKey) -> StorageResult<()> {
    if group.term() != target.term() || group.campus() != target.campus() {
        return Err(StorageError::InvalidCommand {
            field: "course_group.key",
            reason: "identity is outside the refresh target",
        });
    }
    Ok(())
}

fn validate_section_target(target: &TermCampusKey, section: &SectionKey) -> StorageResult<()> {
    if section.term() != target.term() || section.campus() != target.campus() {
        return Err(StorageError::InvalidCommand {
            field: "section.key",
            reason: "identity is outside the refresh target",
        });
    }
    Ok(())
}

fn duplicate_error(field: &'static str) -> StorageError {
    StorageError::InvalidCommand {
        field,
        reason: "contains a duplicate stable identity",
    }
}

fn orphan_error(field: &'static str) -> StorageError {
    StorageError::InvalidCommand {
        field,
        reason: "contains a row whose normalized parent is absent",
    }
}

pub(crate) fn validate_identifier(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> StorageResult<()> {
    if value.is_empty()
        || value.len() > max_bytes
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':' | b'/')
        })
    {
        return Err(StorageError::InvalidCommand {
            field,
            reason: "must be a bounded stable ASCII identifier",
        });
    }
    Ok(())
}

pub(crate) fn validate_safe_code(field: &'static str, value: &str) -> StorageResult<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(StorageError::InvalidCommand {
            field,
            reason: "must be an uppercase stable code of at most 64 bytes",
        });
    }
    Ok(())
}

pub(crate) fn validate_diagnostic_token(value: Option<&str>) -> StorageResult<()> {
    if let Some(value) = value
        && (value.is_empty()
            || value.len() > 64
            || !value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
            }))
    {
        return Err(StorageError::InvalidCommand {
            field: "diagnostic_token",
            reason: "must be a bounded redacted token, never raw upstream detail",
        });
    }
    Ok(())
}

fn validate_catalog_failure_audit(audit: &CatalogFailureAudit) -> StorageResult<()> {
    if audit
        .http_status
        .is_some_and(|status| !(100..=599).contains(&status))
    {
        return Err(StorageError::InvalidCommand {
            field: "http_status",
            reason: "must be a valid HTTP status",
        });
    }
    if audit
        .decoded_bytes
        .is_some_and(|value| value > i64::MAX as u64)
    {
        return Err(StorageError::InvalidCommand {
            field: "decoded_bytes",
            reason: "must fit the durable signed 64-bit range",
        });
    }
    validate_catalog_audit_text("content_type", audit.content_type.as_deref())?;
    validate_catalog_audit_text("content_encoding", audit.content_encoding.as_deref())?;
    validate_catalog_audit_text("error_chain", audit.error_chain.as_deref())?;
    Ok(())
}

fn validate_catalog_audit_text(field: &'static str, value: Option<&str>) -> StorageResult<()> {
    if let Some(value) = value
        && (value.is_empty()
            || value.len() > 4_096
            || value
                .bytes()
                .any(|byte| matches!(byte, b'\0' | b'\r' | b'\n')))
    {
        return Err(StorageError::InvalidCommand {
            field,
            reason: "must be non-empty, bounded, and free of NUL/CR/LF",
        });
    }
    Ok(())
}

fn validate_stored_catalog_failure_audit(audit: &CatalogFailureAudit) -> StorageResult<()> {
    validate_catalog_failure_audit(audit).map_err(|_| StorageError::InvalidStoredProjection {
        table: "catalog_refresh_observations",
        field: "Catalog failure audit",
        reason: "violates the bounded redacted audit contract",
    })
}

pub(crate) fn validate_text(
    field: &'static str,
    value: &str,
    max_bytes: usize,
    allow_empty: bool,
) -> StorageResult<()> {
    if (!allow_empty && value.is_empty()) || value.len() > max_bytes || value.contains('\0') {
        return Err(StorageError::InvalidCommand {
            field,
            reason: "text violates the empty, size, or NUL boundary",
        });
    }
    Ok(())
}

pub(crate) fn validate_optional_text(
    field: &'static str,
    value: Option<&str>,
    max_bytes: usize,
) -> StorageResult<()> {
    if let Some(value) = value {
        validate_text(field, value, max_bytes, true)?;
    }
    Ok(())
}

pub(crate) fn validate_sha256(field: &'static str, value: &str) -> StorageResult<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(StorageError::InvalidCommand {
            field,
            reason: "must be canonical lowercase SHA-256 hex",
        });
    }
    Ok(())
}

fn validate_optional_sha256(field: &'static str, value: Option<&str>) -> StorageResult<()> {
    if let Some(value) = value {
        validate_sha256(field, value)?;
    }
    Ok(())
}

pub(crate) fn validate_timestamp(field: &'static str, value: &str) -> StorageResult<()> {
    OffsetDateTime::parse(value, &Rfc3339).map_err(|_| StorageError::InvalidCommand {
        field,
        reason: "must be an RFC 3339 timestamp",
    })?;
    Ok(())
}

pub(crate) fn validate_timestamp_order(started_at: &str, completed_at: &str) -> StorageResult<()> {
    let started =
        OffsetDateTime::parse(started_at, &Rfc3339).map_err(|_| StorageError::InvalidCommand {
            field: "started_at",
            reason: "must be an RFC 3339 timestamp",
        })?;
    let completed = OffsetDateTime::parse(completed_at, &Rfc3339).map_err(|_| {
        StorageError::InvalidCommand {
            field: "completed_at",
            reason: "must be an RFC 3339 timestamp",
        }
    })?;
    if completed < started {
        return Err(StorageError::InvalidCommand {
            field: "completed_at",
            reason: "must not precede started_at",
        });
    }
    Ok(())
}

pub(crate) fn u64_to_i64(value: u64) -> StorageResult<i64> {
    i64::try_from(value).map_err(|_| StorageError::StoredIntegerOutOfRange)
}

fn optional_u64_to_i64(value: Option<u64>) -> StorageResult<Option<i64>> {
    value.map(u64_to_i64).transpose()
}

pub(crate) fn i64_to_u64(value: i64) -> StorageResult<u64> {
    u64::try_from(value).map_err(|_| StorageError::StoredIntegerOutOfRange)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::ErrorCode;
    use tempfile::TempDir;

    const FTS_INTEGRITY_TARGET: &str = "TERM/CAMPUS";

    #[test]
    fn fts_digest_can_continue_after_a_row_exceeds_its_byte_count() {
        let mut digest = FtsDigest {
            bytes: u64::MAX - 1,
            ..FtsDigest::default()
        };
        let previous = digest.checkpoint();
        assert!(matches!(
            digest.update(&[b"ab"], 2),
            Err(StorageError::StoredIntegerOutOfRange)
        ));
        assert_eq!(digest.checkpoint(), previous);
        digest.update(&[b"c"], 1).unwrap();
        let signature = digest.finish();
        assert_eq!(signature.row_count, 1);
        assert_eq!(signature.document_bytes, u64::MAX);
    }

    #[test]
    fn captured_interrupt_handle_cancels_an_active_operational_statement() {
        let storage = OperationalStorage::open_in_memory().expect("operational storage");
        let interrupt = storage.interrupt_handle();
        let (started_sender, started_receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_sender.send(()).expect("announce query start");
            storage.connection.query_row(
                "WITH RECURSIVE counter(value) AS (
                    VALUES(0)
                    UNION ALL
                    SELECT value + 1 FROM counter WHERE value < 1000000000
                 )
                 SELECT sum(value) FROM counter",
                [],
                |row| row.get::<_, i64>(0),
            )
        });

        started_receiver.recv().expect("query start");
        std::thread::sleep(Duration::from_millis(20));
        interrupt.interrupt();
        let error = worker
            .join()
            .expect("query worker")
            .expect_err("interrupt must stop the active statement");

        assert!(matches!(
            error,
            rusqlite::Error::SqliteFailure(sqlite, _)
                if sqlite.code == ErrorCode::OperationInterrupted
        ));
    }

    fn fts_integrity_fixture() -> Connection {
        let connection = Connection::open_in_memory().expect("in-memory FTS integrity fixture");
        connection
            .execute_batch(
                "CREATE TABLE catalog_course_variants (
                    target_id TEXT NOT NULL,
                    course_string TEXT NOT NULL,
                    fingerprint TEXT NOT NULL,
                    content_version INTEGER NOT NULL,
                    PRIMARY KEY (target_id, course_string, fingerprint)
                );
                CREATE VIRTUAL TABLE catalog_course_fts USING fts5(
                    target_id UNINDEXED,
                    course_string UNINDEXED,
                    fingerprint UNINDEXED,
                    content_version UNINDEXED,
                    document
                );
                INSERT INTO catalog_course_variants
                    (target_id, course_string, fingerprint, content_version)
                VALUES
                    ('TERM/CAMPUS', 'COURSE-A', 'FINGERPRINT-A', 7),
                    ('TERM/CAMPUS', 'COURSE-B', 'FINGERPRINT-B', 7);",
            )
            .expect("create FTS integrity fixture schema");
        connection
    }

    fn replace_fts_rows(connection: &Connection, rows: &[(&str, &str, i64)]) {
        connection
            .execute("DELETE FROM catalog_course_fts", [])
            .expect("clear fixture FTS rows");
        for (course_string, fingerprint, content_version) in rows {
            connection
                .execute(
                    "INSERT INTO catalog_course_fts
                        (target_id, course_string, fingerprint, content_version, document)
                     VALUES (?1, ?2, ?3, ?4, ?2)",
                    params![
                        FTS_INTEGRITY_TARGET,
                        course_string,
                        fingerprint,
                        content_version
                    ],
                )
                .expect("insert fixture FTS row");
        }
    }

    fn fixture_integrity_result(connection: &mut Connection) -> StorageResult<()> {
        let transaction = connection.transaction().expect("fixture transaction");
        let result = verify_fts_integrity(&transaction, FTS_INTEGRITY_TARGET);
        transaction
            .rollback()
            .expect("rollback fixture transaction");
        result
    }

    fn assert_fts_integrity_rejected(connection: &mut Connection) {
        assert!(matches!(
            fixture_integrity_result(connection),
            Err(StorageError::InvalidCommand {
                field: "catalog_course_fts",
                ..
            })
        ));
    }

    #[test]
    fn fts5_query_builder_quotes_every_literal_and_doubles_embedded_quotes() {
        let tokens = CourseTextSearchTokens::try_new(["alpha", "say\"hello", "OR"])
            .expect("valid literal tokens");
        assert_eq!(
            fts5_literal_and_query(&tokens),
            "\"alpha\" AND \"say\"\"hello\" AND \"OR\""
        );
    }

    #[test]
    fn fts_integrity_requires_a_bijection_without_duplicates_and_matching_versions() {
        let mut connection = fts_integrity_fixture();

        replace_fts_rows(
            &connection,
            &[
                ("COURSE-A", "FINGERPRINT-A", 7),
                ("COURSE-B", "FINGERPRINT-B", 7),
            ],
        );
        fixture_integrity_result(&mut connection).expect("valid one-to-one FTS projection");

        replace_fts_rows(&connection, &[("COURSE-A", "FINGERPRINT-A", 7)]);
        assert_fts_integrity_rejected(&mut connection);

        // Equal cardinality alone is insufficient: the orphan must expose the
        // corresponding missing serving variant.
        replace_fts_rows(
            &connection,
            &[
                ("COURSE-A", "FINGERPRINT-A", 7),
                ("COURSE-X", "FINGERPRINT-X", 7),
            ],
        );
        assert_fts_integrity_rejected(&mut connection);

        // This also preserves cardinality while replacing COURSE-B with a
        // duplicate COURSE-A key.
        replace_fts_rows(
            &connection,
            &[
                ("COURSE-A", "FINGERPRINT-A", 7),
                ("COURSE-A", "FINGERPRINT-A", 7),
            ],
        );
        assert_fts_integrity_rejected(&mut connection);

        replace_fts_rows(
            &connection,
            &[
                ("COURSE-A", "FINGERPRINT-A", 7),
                ("COURSE-B", "FINGERPRINT-B", 8),
            ],
        );
        assert_fts_integrity_rejected(&mut connection);
    }

    #[test]
    fn fts_integrity_query_scans_the_unindexed_virtual_table_once() {
        let connection = fts_integrity_fixture();
        let explain = format!("EXPLAIN QUERY PLAN {VERIFY_FTS_INTEGRITY_SQL}");
        let mut statement = connection.prepare(&explain).expect("prepare query plan");
        let details = statement
            .query_map([FTS_INTEGRITY_TARGET], |row| row.get::<_, String>(3))
            .expect("explain FTS integrity query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect FTS integrity query plan");
        let virtual_table_scans = details
            .iter()
            .filter(|detail| {
                detail.contains("VIRTUAL TABLE") && detail.contains("catalog_course_fts")
            })
            .count();

        assert_eq!(
            virtual_table_scans, 1,
            "FTS target rows must be materialized by one virtual-table scan: {details:#?}"
        );
    }

    #[test]
    fn file_backed_storage_uses_wal_for_serving_reads_during_a_write() {
        let temp = TempDir::new().expect("temporary database directory");
        let path = temp.path().join("operational.sqlite");
        let mut writer = OperationalStorage::open(&path).expect("writer storage");
        let reader = OperationalStorage::open(&path).expect("serving storage");

        let writer_mode = writer
            .connection
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .expect("writer journal mode");
        let reader_mode = reader
            .connection
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .expect("reader journal mode");
        assert!(writer_mode.eq_ignore_ascii_case("wal"));
        assert!(reader_mode.eq_ignore_ascii_case("wal"));

        let transaction = writer
            .connection
            .transaction_with_behavior(TransactionBehavior::Exclusive)
            .expect("exclusive writer transaction");
        transaction
            .execute(
                "UPDATE bcsp_operational_migrations SET name = name WHERE migration_id = 1",
                [],
            )
            .expect("hold a real write transaction");

        assert!(
            !reader
                .migration_records()
                .expect("serving read must not wait for writer commit")
                .is_empty()
        );
        transaction.rollback().expect("rollback synthetic write");
    }
}
