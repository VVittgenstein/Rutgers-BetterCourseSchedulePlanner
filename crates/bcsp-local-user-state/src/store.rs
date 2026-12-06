use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use bcsp_contracts::{
    OpenEpisodeId, OpenEpisodeState, SectionKey, TraceId, WatchNotificationMode, WatchPolicyV1,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
};
use sha2::{Digest, Sha256};

use crate::migration::{apply_migrations, read_migration_records};
use crate::{
    DesiredWatch, DesiredWatchAuthority, DesiredWatchBatchCommand, DesiredWatchBatchCommitted,
    DesiredWatchBatchDecision, DesiredWatchBatchOutcome, DesiredWatchBatchReceiptOutcome,
    DesiredWatchBudget, DesiredWatchBudgetKind, DesiredWatchCommand, DesiredWatchCommitted,
    DesiredWatchCounters, DesiredWatchEntry, DesiredWatchMutationOutcome, DesiredWatchReceipt,
    DesiredWatchReceiptOutcome, DesiredWatchRotation, EpisodeActionInput, EpisodeActionKind,
    EpisodeActionRecord, EpisodeDisposition, EpisodeHistoryIdentity, EpisodeHistorySummary,
    EpisodeSummaryInput, HistoryFilter, HistoryPage, HistoryWriteOutcome, LocalSettings,
    MAX_DESIRED_WATCH_RECEIPTS, MAX_DESIRED_WATCH_TOMBSTONES, MAX_DESIRED_WATCHES,
    MAX_SELECTED_SECTIONS, PageRequest, PersonalMigrationRecord, PersonalResetResult,
    PersonalStateError, PersonalStateResult, PersonalStateSnapshot, PersonalTableCounts,
    PersonalTransactionState, SelectionMutation, SettingsRevision, SqliteConfiguration,
    StoredSettings, UnixMillis, UserStateRevision, WAL_JOURNAL_SIZE_LIMIT_BYTES, WalCheckpoint,
    WalCheckpointMode,
};

// A first-load Catalog publication can hold SQLite's single writer slot for
// tens of seconds on a clean low-resource Windows machine. Personal mutations
// run on blocking workers, so waiting here preserves the user action without
// starving the async HTTP runtime or returning a transient 500.
const BUSY_TIMEOUT: Duration = Duration::from_secs(120);
// Every authority counter crosses the wire to a JavaScript client, so the
// table bounds them here rather than at u64.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

pub struct PersonalStateStore {
    pub(crate) connection: Connection,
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
                return Cow::Owned(std::path::PathBuf::from(rest));
            }
        }
    }
    Cow::Borrowed(path)
}

impl PersonalStateStore {
    pub fn open(path: impl AsRef<Path>) -> PersonalStateResult<Self> {
        let mut connection = Connection::open(sqlite_open_path(path.as_ref()))?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        // Bounds the log FILE after a checkpoint has reset the log; it does
        // nothing while a reader pins the log, which is what the runtime's
        // maintenance policy and `transaction_state` exist for.
        let journal_size_limit = connection.pragma_update_and_check(
            None,
            "journal_size_limit",
            i64::try_from(WAL_JOURNAL_SIZE_LIMIT_BYTES)
                .map_err(|_| PersonalStateError::SqliteConfiguration("journal_size_limit"))?,
            |row| row.get::<_, i64>(0),
        )?;
        if u64::try_from(journal_size_limit) != Ok(WAL_JOURNAL_SIZE_LIMIT_BYTES) {
            return Err(PersonalStateError::SqliteConfiguration(
                "journal_size_limit",
            ));
        }
        apply_migrations(&mut connection)?;

        let store = Self { connection };
        let configuration = store.sqlite_configuration()?;
        if !configuration.foreign_keys {
            return Err(PersonalStateError::SqliteConfiguration("foreign_keys"));
        }
        if !configuration.journal_mode.eq_ignore_ascii_case("wal") {
            return Err(PersonalStateError::SqliteConfiguration("journal_mode"));
        }
        if configuration.busy_timeout_ms < BUSY_TIMEOUT.as_millis() as u64 {
            return Err(PersonalStateError::SqliteConfiguration("busy_timeout"));
        }
        Ok(store)
    }

    pub fn sqlite_configuration(&self) -> PersonalStateResult<SqliteConfiguration> {
        let journal_mode = self
            .connection
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?;
        let foreign_keys = self
            .connection
            .pragma_query_value(None, "foreign_keys", |row| row.get::<_, bool>(0))?;
        let busy_timeout_ms = self
            .connection
            .pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0))?;
        Ok(SqliteConfiguration {
            journal_mode,
            foreign_keys,
            busy_timeout_ms: nonnegative_i64_to_u64(busy_timeout_ms)?,
        })
    }

    pub fn migration_records(&self) -> PersonalStateResult<Vec<PersonalMigrationRecord>> {
        read_migration_records(&self.connection)
    }

    pub fn settings(&self) -> PersonalStateResult<StoredSettings> {
        load_settings(&self.connection)
    }

    pub fn compare_and_swap_settings(
        &mut self,
        expected_state_revision: UserStateRevision,
        expected_revision: SettingsRevision,
        next: &LocalSettings,
    ) -> PersonalStateResult<StoredSettings> {
        let _ = SettingsRevision::try_from(expected_revision.get())?;
        next.validate()?;
        let settings_json = serde_json::to_string(next)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_user_state_revision(&transaction, expected_state_revision)?;
        let current = load_settings(&transaction)?;
        if current.revision != expected_revision {
            return Err(PersonalStateError::RevisionConflict {
                expected: expected_revision.get(),
                actual: current.revision.get(),
            });
        }
        let next_revision = current
            .revision
            .get()
            .checked_add(1)
            .ok_or(PersonalStateError::RevisionOverflow)?;
        let next_revision_sql = u64_to_i64(next_revision)?;
        transaction.execute(
            "INSERT INTO personal_settings_v1(singleton_id, revision, settings_json)
             VALUES (1, ?1, ?2)
             ON CONFLICT(singleton_id) DO UPDATE SET
                 revision = excluded.revision,
                 settings_json = excluded.settings_json",
            params![next_revision_sql, settings_json],
        )?;
        transaction.commit()?;
        Ok(StoredSettings {
            revision: SettingsRevision::from_stored(next_revision),
            value: next.clone(),
        })
    }

    pub fn selected_sections(&self) -> PersonalStateResult<Vec<SectionKey>> {
        load_selected_sections(&self.connection)
    }

    pub fn replace_selected_sections(
        &mut self,
        expected_state_revision: UserStateRevision,
        sections: &[SectionKey],
    ) -> PersonalStateResult<()> {
        validate_selection(sections)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_user_state_revision(&transaction, expected_state_revision)?;
        replace_selection(&transaction, sections)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn add_selected_section(
        &mut self,
        expected_state_revision: UserStateRevision,
        section: SectionKey,
    ) -> PersonalStateResult<SelectionMutation> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_user_state_revision(&transaction, expected_state_revision)?;
        let mut selected = load_selected_sections(&transaction)?;
        if let Some(position) = selected.iter().position(|value| value == &section) {
            return Ok(SelectionMutation::AlreadySelected {
                position: u8::try_from(position)
                    .map_err(|_| PersonalStateError::StoredIntegerOutOfRange)?,
            });
        }
        if selected.len() >= MAX_SELECTED_SECTIONS {
            return Err(PersonalStateError::SelectionLimitExceeded {
                maximum: MAX_SELECTED_SECTIONS,
            });
        }
        selected.push(section);
        replace_selection(&transaction, &selected)?;
        transaction.commit()?;
        Ok(SelectionMutation::Added {
            position: u8::try_from(selected.len() - 1)
                .map_err(|_| PersonalStateError::StoredIntegerOutOfRange)?,
        })
    }

    /// The desired-watch intents a bootstrap should show, ordered by section
    /// key. Tombstones (`desired = 0`) are excluded, so this stays the exact
    /// shape protocol v1 already ships -- the authority state below is not on
    /// the wire until the frontend slice lands.
    pub fn desired_watches(&self) -> PersonalStateResult<Vec<DesiredWatch>> {
        load_desired_watches(&self.connection)
    }

    /// The full authority state: generation, counters, and every row
    /// INCLUDING tombstones.
    ///
    /// A tombstone is load-bearing rather than debris: a section whose row was
    /// deleted has no revision to compare a late `basedOnRevision` against, so
    /// a delayed START would be admitted and would resurrect intent the user
    /// had cancelled. Callers therefore see removals, not absences.
    pub fn desired_watch_authority(&self) -> PersonalStateResult<DesiredWatchAuthority> {
        // One WAL snapshot for both halves: counters read separately from rows
        // can straddle a concurrent Full Reset and report a generation that
        // never went with those rows.
        self.consistent_read(|store| {
            Ok(DesiredWatchAuthority {
                counters: load_desired_watch_counters(&store.connection)?,
                entries: load_desired_watch_entries(&store.connection)?,
            })
        })
    }

    /// Commits one client compare-and-swap against a section's desired-watch
    /// row.
    ///
    /// The checks run in the frozen order, inside one IMMEDIATE transaction,
    /// because the order IS the contract: a caller whose generation is gone
    /// must not also be told its id collided, and a caller at the cap must
    /// not be told its revision was stale.
    ///
    /// A TERMINAL rejection is recorded in the ledger and its transaction is
    /// committed -- receipt only, never the row and never the counters. That
    /// is what makes a refusal an answer instead of a guess about timing: a
    /// rejection that left no trace could be retried later against a world
    /// that had changed and quietly succeed, so the user would be told "no"
    /// and then get "yes" for the very same mutation. `StaleGeneration` and
    /// `MutationIdConflict` are the two terminal answers that stay unwritten:
    /// the first is decided before the ledger is consulted at all, and the
    /// second is derived from a row that already exists.
    ///
    /// Nothing here asks whether the section can actually be WATCHED. The
    /// target's campus, its term window, whether the catalog publishes it and
    /// whether the integrity gate has released it are all conditions of
    /// MATERIALIZING the intent, and every one of them can change after the
    /// user has expressed it. Deciding them at write time would either freeze
    /// a passing condition into a permanent receipted refusal or throw away a
    /// user's intent because a snapshot happened to be rebuilding. The
    /// authority stores what the user asked for; the coordinator reports what
    /// it could do about it.
    pub fn commit_desired_watch_mutation(
        &mut self,
        command: &DesiredWatchCommand,
    ) -> PersonalStateResult<DesiredWatchMutationOutcome> {
        let policy_json = command
            .policy
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let fingerprint = command_fingerprint(command, policy_json.as_deref());
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 1. Generation. A command from before a Full Reset is not stale in
        //    the revision sense -- the authority it spoke about no longer
        //    exists -- so it is refused without leaving a receipt behind.
        let counters = load_desired_watch_counters(&transaction)?;
        if command.authority_generation != counters.authority_generation {
            return Ok(DesiredWatchMutationOutcome::StaleGeneration {
                current: counters.authority_generation,
            });
        }

        if load_desired_watch_batch_receipt(
            &transaction,
            counters.authority_generation,
            command.mutation_id,
        )?
        .is_some()
        {
            return Ok(DesiredWatchMutationOutcome::BatchMutationIdConflict);
        }

        // 2. Receipt. A repeated id replays what it decided the first time;
        //    a reused id carrying a different command is reported FROM the
        //    row that exists, never by inserting a second one.
        if let Some(receipt) = load_desired_watch_receipt(
            &transaction,
            counters.authority_generation,
            command.mutation_id,
        )? {
            return Ok(
                if receipt.section == command.section && receipt.fingerprint == fingerprint {
                    DesiredWatchMutationOutcome::Replayed(receipt.outcome)
                } else {
                    DesiredWatchMutationOutcome::MutationIdConflict(receipt)
                },
            );
        }

        // 3. Ledger budget. Every path from here on writes a receipt --
        //    commits and terminal rejections alike -- so a full ledger has to
        //    stop the mutation BEFORE it is decided. Deciding first and then
        //    failing to record it would hand out an answer that a retry could
        //    contradict, which is the whole reason the ledger exists. Replays
        //    are already past this point: they need no new row.
        let budget = desired_watch_budget_within(&transaction)?;
        if budget.receipts >= MAX_DESIRED_WATCH_RECEIPTS {
            return Ok(DesiredWatchMutationOutcome::AuthorityFull(
                DesiredWatchBudgetKind::Receipts,
            ));
        }

        // 4. Revision. An absent row reads as 0, and a tombstone does not,
        //    which is the whole reason removals leave one behind.
        let existing = load_desired_watch_row(&transaction, &command.section)?;
        let current_revision = existing.as_ref().map_or(0, |row| row.revision);
        if command.based_on_revision != current_revision {
            return record_terminal_rejection(
                transaction,
                &counters,
                command,
                &fingerprint,
                DesiredWatchReceiptOutcome::StaleRevision {
                    current: current_revision,
                },
            );
        }

        // 5. The product cap, for a command that asks to watch. This is the
        //    only admission rule the authority has, and it is about the
        //    authority's own contents rather than about the world.
        //
        //    A POST-STATE test, deliberately: only 0 -> 1 consumes a slot, so
        //    editing the policy of an already-watched section still
        //    commits. Testing "count < the cap" instead would refuse it.
        if command.desired() {
            let already_desired = existing.as_ref().is_some_and(|row| row.desired);
            if !already_desired && desired_watch_count(&transaction)? >= MAX_DESIRED_WATCHES as u64
            {
                return record_terminal_rejection(
                    transaction,
                    &counters,
                    command,
                    &fingerprint,
                    DesiredWatchReceiptOutcome::LimitExceeded {
                        maximum: MAX_DESIRED_WATCHES,
                    },
                );
            }
        }

        // 6. Removal-history budget, for a write that adds to it. A STOP is
        //    refused here rather than allowed to exceed the cap, and refused
        //    NON-terminally: a watch the user cannot turn off is worse than
        //    any silence, so the answer is "not until the authority is
        //    rotated", not "no".
        if adds_a_tombstone(existing.as_ref(), command.desired())
            && budget.tombstones >= MAX_DESIRED_WATCH_TOMBSTONES
        {
            return Ok(DesiredWatchMutationOutcome::AuthorityFull(
                DesiredWatchBudgetKind::Tombstones,
            ));
        }

        // 7. Write.
        let committed = apply_desired_watch_write(
            &transaction,
            &command.section,
            policy_json.as_deref(),
            existing.as_ref(),
            &counters,
        )?;
        write_desired_watch_receipt(
            &transaction,
            counters.authority_generation,
            command,
            &fingerprint,
            DesiredWatchReceiptOutcome::committed(committed),
        )?;
        transaction.commit()?;
        Ok(DesiredWatchMutationOutcome::Committed(committed))
    }

    /// Commits one local gesture atomically and records one durable receipt.
    ///
    /// Every command is validated against the same pre-state. No authority
    /// row is written until generation, ID ownership, revisions, product cap,
    /// and tombstone/receipt budgets all pass. The row writes and the single
    /// batch receipt then commit in one SQLite transaction, so a crash cannot
    /// expose a prefix of the gesture.
    pub fn commit_desired_watch_batch(
        &mut self,
        authority_generation: u64,
        mutation_id: TraceId,
        commands: &[DesiredWatchBatchCommand],
    ) -> PersonalStateResult<DesiredWatchBatchDecision> {
        let sections = commands
            .iter()
            .map(|command| command.section.clone())
            .collect::<BTreeSet<_>>();
        if commands.is_empty()
            || commands.len() > MAX_DESIRED_WATCHES
            || sections.len() != commands.len()
        {
            return Err(PersonalStateError::InvalidDesiredWatchBatch);
        }

        let policy_json = commands
            .iter()
            .map(|command| {
                command
                    .policy
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let fingerprint = batch_command_fingerprint(commands, &policy_json);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let counters = load_desired_watch_counters(&transaction)?;
        let generation = authority_generation;
        if generation != counters.authority_generation {
            return Ok(DesiredWatchBatchDecision {
                replayed: false,
                outcome: DesiredWatchBatchOutcome::StaleGeneration {
                    current: counters.authority_generation,
                },
            });
        }

        if load_desired_watch_receipt(&transaction, generation, mutation_id)?.is_some() {
            return Ok(DesiredWatchBatchDecision {
                replayed: false,
                outcome: DesiredWatchBatchOutcome::MutationIdConflict,
            });
        }
        if let Some(receipt) =
            load_desired_watch_batch_receipt(&transaction, generation, mutation_id)?
        {
            if receipt.fingerprint != fingerprint {
                return Ok(DesiredWatchBatchDecision {
                    replayed: false,
                    outcome: DesiredWatchBatchOutcome::MutationIdConflict,
                });
            }
            return Ok(batch_decision_from_receipt(receipt.outcome));
        }

        let budget = desired_watch_budget_within(&transaction)?;
        if budget.receipts >= MAX_DESIRED_WATCH_RECEIPTS {
            return Ok(DesiredWatchBatchDecision {
                replayed: false,
                outcome: DesiredWatchBatchOutcome::AuthorityFull(DesiredWatchBudgetKind::Receipts),
            });
        }

        let existing = commands
            .iter()
            .map(|command| load_desired_watch_row(&transaction, &command.section))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(current) = commands
            .iter()
            .zip(&existing)
            .find_map(|(command, existing)| {
                let current = existing.as_ref().map_or(0, |row| row.revision);
                (command.based_on_revision != current).then_some(current)
            })
        {
            let outcome = DesiredWatchBatchReceiptOutcome::StaleRevision { current };
            write_desired_watch_batch_receipt(
                &transaction,
                generation,
                mutation_id,
                &fingerprint,
                &outcome,
            )?;
            transaction.commit()?;
            return Ok(DesiredWatchBatchDecision {
                replayed: false,
                outcome: DesiredWatchBatchOutcome::StaleRevision { current },
            });
        }

        let mut desired_after = desired_watch_count(&transaction)?;
        for (command, existing) in commands.iter().zip(&existing) {
            let was_desired = existing.as_ref().is_some_and(|row| row.desired);
            match (was_desired, command.desired()) {
                (false, true) => desired_after = desired_after.saturating_add(1),
                (true, false) => desired_after = desired_after.saturating_sub(1),
                _ => {}
            }
        }
        if desired_after > MAX_DESIRED_WATCHES as u64 {
            let outcome = DesiredWatchBatchReceiptOutcome::LimitExceeded {
                maximum: MAX_DESIRED_WATCHES,
            };
            write_desired_watch_batch_receipt(
                &transaction,
                generation,
                mutation_id,
                &fingerprint,
                &outcome,
            )?;
            transaction.commit()?;
            return Ok(DesiredWatchBatchDecision {
                replayed: false,
                outcome: DesiredWatchBatchOutcome::LimitExceeded {
                    maximum: MAX_DESIRED_WATCHES,
                },
            });
        }

        let mut tombstones_after = budget.tombstones;
        for (command, existing) in commands.iter().zip(&existing) {
            let was_tombstone = existing.as_ref().is_some_and(|row| !row.desired);
            let will_be_tombstone = !command.desired();
            match (was_tombstone, will_be_tombstone) {
                (false, true) => tombstones_after = tombstones_after.saturating_add(1),
                (true, false) => tombstones_after = tombstones_after.saturating_sub(1),
                _ => {}
            }
        }
        if tombstones_after > MAX_DESIRED_WATCH_TOMBSTONES {
            return Ok(DesiredWatchBatchDecision {
                replayed: false,
                outcome: DesiredWatchBatchOutcome::AuthorityFull(
                    DesiredWatchBudgetKind::Tombstones,
                ),
            });
        }

        let mut rolling_counters = counters;
        let mut committed = Vec::with_capacity(commands.len());
        for ((command, policy_json), existing) in commands.iter().zip(&policy_json).zip(&existing) {
            let result = apply_desired_watch_write(
                &transaction,
                &command.section,
                policy_json.as_deref(),
                existing.as_ref(),
                &rolling_counters,
            )?;
            rolling_counters.revision_counter = result.revision;
            if result.epoch_changed {
                rolling_counters.materialization_counter = result.materialization_epoch;
            }
            committed.push(DesiredWatchBatchCommitted::new(
                command.section.clone(),
                result,
            ));
        }
        let receipt = DesiredWatchBatchReceiptOutcome::Committed {
            committed: committed.clone(),
        };
        write_desired_watch_batch_receipt(
            &transaction,
            generation,
            mutation_id,
            &fingerprint,
            &receipt,
        )?;
        transaction.commit()?;
        Ok(DesiredWatchBatchDecision {
            replayed: false,
            outcome: DesiredWatchBatchOutcome::Committed(committed),
        })
    }

    /// How full the two rotation budgets are, read in one snapshot.
    ///
    /// Read separately they could straddle a rotation and report a pair that
    /// never existed together, which is exactly the kind of number a caller
    /// would act on by rotating again.
    pub fn desired_watch_budget(&self) -> PersonalStateResult<DesiredWatchBudget> {
        let counts = self.connection.query_row(
            "SELECT
                 (SELECT COUNT(*) FROM personal_desired_watches_v1 WHERE desired = 0),
                 (SELECT COUNT(*) FROM personal_desired_watch_receipts_v1) +
                 (SELECT COUNT(*) FROM personal_desired_watch_batch_receipts_v1)",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        Ok(DesiredWatchBudget {
            tombstones: nonnegative_i64_to_u64(counts.0)?,
            receipts: nonnegative_i64_to_u64(counts.1)?,
        })
    }

    /// Rotates the authority: a new generation, the surviving rows carried
    /// over and renumbered, and the rest of the removal history and the whole
    /// ledger cleared.
    ///
    /// This is the only operation that can free either budget, because a
    /// tombstone and a receipt are both only safe to drop once no client can
    /// still be holding a number that refers to them -- which raising the
    /// generation is what guarantees. All of it is one transaction: a
    /// generation raised without the rows carried over would drop live intent
    /// on the floor.
    ///
    /// `preserve_tombstones` is the caller's list of sections whose removal
    /// has NOT finished in the physical world. Raising the generation makes a
    /// tombstone safe to drop as a compare-and-swap guard, but it says nothing
    /// about the watch the removal was meant to stop: for a section whose
    /// teardown failed, the tombstone is also the only row the read has to
    /// hang `pendingDisarm` on, and dropping it makes a watch that is still
    /// alive and can still ring vanish from every page and every control. So
    /// those rows are carried over and renumbered like any other survivor, and
    /// become droppable at the next rotation after the teardown finishes.
    /// Nothing else is preserved, and the set is bounded by the physical watch
    /// cap rather than by the removal history's budget.
    ///
    /// `actor_incarnation` is deliberately untouched: rotation is authority
    /// maintenance, not a new actor, and the frame sequence the actor keeps
    /// under that incarnation must not restart.
    pub fn rotate_desired_watch_authority(
        &mut self,
        preserve_tombstones: &BTreeSet<SectionKey>,
    ) -> PersonalStateResult<DesiredWatchRotation> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let counters = load_desired_watch_counters(&transaction)?;
        let authority_generation = next_counter(counters.authority_generation)?;
        let (survivors, dropped): (Vec<_>, Vec<_>) = load_desired_watch_entries(&transaction)?
            .into_iter()
            .partition(|entry| {
                !entry.is_tombstone() || preserve_tombstones.contains(&entry.section)
            });
        // Row by row rather than one blanket `DELETE ... WHERE desired = 0`,
        // because the blanket form cannot express the exception and a
        // preserved row deleted here would be gone before it was rewritten.
        for entry in &dropped {
            transaction.execute(
                "DELETE FROM personal_desired_watches_v1
                  WHERE term_id = ?1 AND campus_code = ?2 AND section_index = ?3",
                params![
                    entry.section.term().as_str(),
                    entry.section.campus().as_str(),
                    entry.section.index().as_str(),
                ],
            )?;
        }
        let deleted_tombstones = u64::try_from(dropped.len())
            .map_err(|_| PersonalStateError::StoredIntegerOutOfRange)?;
        let deleted_single_receipts =
            transaction.execute("DELETE FROM personal_desired_watch_receipts_v1", [])?;
        let deleted_batch_receipts =
            transaction.execute("DELETE FROM personal_desired_watch_batch_receipts_v1", [])?;
        let deleted_receipts = u64::try_from(
            deleted_single_receipts
                .checked_add(deleted_batch_receipts)
                .ok_or(PersonalStateError::StoredIntegerOutOfRange)?,
        )
        .map_err(|_| PersonalStateError::StoredIntegerOutOfRange)?;

        // A new generation starts its numbering over: every client has to
        // re-read anyway, because anything still holding an old generation is
        // refused at step one.
        let mut retained = Vec::with_capacity(survivors.len());
        for (index, entry) in survivors.into_iter().enumerate() {
            let number = u64::try_from(index + 1)
                .map_err(|_| PersonalStateError::StoredIntegerOutOfRange)?;
            transaction.execute(
                "UPDATE personal_desired_watches_v1
                    SET revision = ?4, materialization_epoch = ?4
                  WHERE term_id = ?1 AND campus_code = ?2 AND section_index = ?3",
                params![
                    entry.section.term().as_str(),
                    entry.section.campus().as_str(),
                    entry.section.index().as_str(),
                    u64_to_i64(number)?,
                ],
            )?;
            retained.push(DesiredWatchEntry {
                revision: number,
                materialization_epoch: number,
                ..entry
            });
        }
        let allocated = u64::try_from(retained.len())
            .map_err(|_| PersonalStateError::StoredIntegerOutOfRange)?;
        transaction.execute(
            "UPDATE personal_state_metadata_v1
                SET desired_watch_authority_generation = ?1,
                    desired_watch_revision_counter = ?2,
                    desired_watch_materialization_counter = ?2
              WHERE singleton_id = 1",
            params![u64_to_i64(authority_generation)?, u64_to_i64(allocated)?],
        )?;
        transaction.commit()?;
        Ok(DesiredWatchRotation {
            authority_generation,
            deleted_tombstones,
            deleted_receipts,
            retained,
        })
    }

    pub fn upsert_episode_summary(
        &mut self,
        summary: &EpisodeSummaryInput,
    ) -> PersonalStateResult<()> {
        summary.validate()?;
        let identity = &summary.identity;
        let disposition_json = summary
            .disposition
            .map(|disposition| serde_json::to_string(&disposition))
            .transpose()?;
        self.connection.execute(
            "INSERT INTO personal_episode_summaries_v1(
                term_id, campus_code, section_index, run_id, episode_id, state, mode,
                first_observed_at_ms, last_observed_at_ms, acknowledged_at_ms,
                timed_out_at_ms, closed_at_ms, disposition_json, audible_count,
                observation_count, last_observation_id
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16
             )
             ON CONFLICT(term_id, campus_code, section_index, run_id, episode_id)
             DO UPDATE SET
                state = excluded.state,
                mode = excluded.mode,
                first_observed_at_ms = excluded.first_observed_at_ms,
                last_observed_at_ms = excluded.last_observed_at_ms,
                acknowledged_at_ms = excluded.acknowledged_at_ms,
                timed_out_at_ms = excluded.timed_out_at_ms,
                closed_at_ms = excluded.closed_at_ms,
                disposition_json = excluded.disposition_json,
                audible_count = excluded.audible_count,
                observation_count = excluded.observation_count,
                last_observation_id = excluded.last_observation_id",
            params![
                identity.section_key.term().as_str(),
                identity.section_key.campus().as_str(),
                identity.section_key.index().as_str(),
                identity.run_id.to_string(),
                identity.episode_id.trace_id().to_string(),
                episode_state_wire(summary.state),
                notification_mode_wire(summary.mode),
                summary.first_observed_at.get(),
                summary.last_observed_at.get(),
                summary.acknowledged_at.map(UnixMillis::get),
                summary.timed_out_at.map(UnixMillis::get),
                summary.closed_at.map(UnixMillis::get),
                disposition_json,
                u64_to_i64(summary.audible_count)?,
                u64_to_i64(summary.observation_count.get())?,
                summary.last_observation_id.to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn append_episode_action(
        &mut self,
        action: &EpisodeActionInput,
    ) -> PersonalStateResult<HistoryWriteOutcome> {
        if action.occurred_at.get() < 0 {
            return Err(crate::SettingValueError::NegativeTimestamp.into());
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = load_action_by_id(&transaction, action.action_id)? {
            if existing == *action {
                return Ok(HistoryWriteOutcome::AlreadyPresent);
            }
            return Err(PersonalStateError::ActionIdConflict);
        }
        if !episode_summary_exists(&transaction, &action.identity)? {
            return Err(PersonalStateError::EpisodeSummaryNotFound);
        }
        let identity = &action.identity;
        transaction.execute(
            "INSERT INTO personal_episode_actions_v1(
                action_id, term_id, campus_code, section_index, run_id, episode_id,
                action_kind, occurred_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                action.action_id.to_string(),
                identity.section_key.term().as_str(),
                identity.section_key.campus().as_str(),
                identity.section_key.index().as_str(),
                identity.run_id.to_string(),
                identity.episode_id.trace_id().to_string(),
                action.kind.wire_name(),
                action.occurred_at.get(),
            ],
        )?;
        transaction.commit()?;
        Ok(HistoryWriteOutcome::Inserted)
    }

    pub fn episode_history(
        &self,
        filter: &HistoryFilter,
        page: PageRequest,
    ) -> PersonalStateResult<HistoryPage<EpisodeHistorySummary>> {
        let page = PageRequest::try_new(page.offset, page.limit)?;
        let query = build_history_filter("s", filter, true);
        let count_sql = format!(
            "SELECT COUNT(*) FROM personal_episode_summaries_v1 AS s{}",
            query.where_sql
        );
        let count = self.connection.query_row(
            &count_sql,
            params_from_iter(query.params.iter()),
            |row| row.get::<_, i64>(0),
        )?;

        let data_sql = format!(
            "SELECT
                s.term_id, s.campus_code, s.section_index, s.run_id, s.episode_id,
                s.state, s.mode, s.first_observed_at_ms, s.last_observed_at_ms,
                s.acknowledged_at_ms, s.timed_out_at_ms, s.closed_at_ms,
                s.disposition_json, s.audible_count, s.observation_count,
                s.last_observation_id,
                (SELECT COUNT(*) FROM personal_episode_actions_v1 AS a
                 WHERE a.term_id = s.term_id AND a.campus_code = s.campus_code
                   AND a.section_index = s.section_index AND a.run_id = s.run_id
                   AND a.episode_id = s.episode_id) AS action_count
             FROM personal_episode_summaries_v1 AS s{}
             ORDER BY s.last_observed_at_ms DESC, s.term_id, s.campus_code,
                      s.section_index, s.run_id, s.episode_id
             LIMIT ? OFFSET ?",
            query.where_sql
        );
        let mut data_params = query.params;
        data_params.push(SqlValue::Integer(i64::from(page.limit)));
        data_params.push(SqlValue::Integer(
            i64::try_from(page.offset).map_err(|_| PersonalStateError::InvalidPageOffset)?,
        ));
        let mut statement = self.connection.prepare(&data_sql)?;
        let rows = statement.query_map(params_from_iter(data_params.iter()), |row| {
            Ok(RawSummary {
                term: row.get(0)?,
                campus: row.get(1)?,
                section_index: row.get(2)?,
                run_id: row.get(3)?,
                episode_id: row.get(4)?,
                state: row.get(5)?,
                mode: row.get(6)?,
                first_observed_at_ms: row.get(7)?,
                last_observed_at_ms: row.get(8)?,
                acknowledged_at_ms: row.get(9)?,
                timed_out_at_ms: row.get(10)?,
                closed_at_ms: row.get(11)?,
                disposition_json: row.get(12)?,
                audible_count: row.get(13)?,
                observation_count: row.get(14)?,
                last_observation_id: row.get(15)?,
                action_count: row.get(16)?,
            })
        })?;
        let raw = rows.collect::<Result<Vec<_>, _>>()?;
        let items = raw
            .into_iter()
            .map(parse_summary)
            .collect::<PersonalStateResult<Vec<_>>>()?;
        Ok(HistoryPage {
            items,
            total: nonnegative_i64_to_u64(count)?,
            offset: page.offset,
            limit: page.limit,
        })
    }

    pub fn episode_actions(
        &self,
        filter: &HistoryFilter,
        page: PageRequest,
    ) -> PersonalStateResult<HistoryPage<EpisodeActionRecord>> {
        let page = PageRequest::try_new(page.offset, page.limit)?;
        let query = build_history_filter("a", filter, false);
        let count_sql = format!(
            "SELECT COUNT(*) FROM personal_episode_actions_v1 AS a{}",
            query.where_sql
        );
        let count = self.connection.query_row(
            &count_sql,
            params_from_iter(query.params.iter()),
            |row| row.get::<_, i64>(0),
        )?;
        let data_sql = format!(
            "SELECT a.action_id, a.term_id, a.campus_code, a.section_index,
                    a.run_id, a.episode_id, a.action_kind, a.occurred_at_ms
             FROM personal_episode_actions_v1 AS a{}
             ORDER BY a.occurred_at_ms DESC, a.action_id
             LIMIT ? OFFSET ?",
            query.where_sql
        );
        let mut data_params = query.params;
        data_params.push(SqlValue::Integer(i64::from(page.limit)));
        data_params.push(SqlValue::Integer(
            i64::try_from(page.offset).map_err(|_| PersonalStateError::InvalidPageOffset)?,
        ));
        let mut statement = self.connection.prepare(&data_sql)?;
        let rows = statement.query_map(params_from_iter(data_params.iter()), |row| {
            Ok(RawAction {
                action_id: row.get(0)?,
                term: row.get(1)?,
                campus: row.get(2)?,
                section_index: row.get(3)?,
                run_id: row.get(4)?,
                episode_id: row.get(5)?,
                kind: row.get(6)?,
                occurred_at_ms: row.get(7)?,
            })
        })?;
        let raw = rows.collect::<Result<Vec<_>, _>>()?;
        let items = raw
            .into_iter()
            .map(parse_action)
            .collect::<PersonalStateResult<Vec<_>>>()?;
        Ok(HistoryPage {
            items,
            total: nonnegative_i64_to_u64(count)?,
            offset: page.offset,
            limit: page.limit,
        })
    }

    pub fn delete_episode_history(
        &mut self,
        identity: &EpisodeHistoryIdentity,
    ) -> PersonalStateResult<bool> {
        let changed = self.connection.execute(
            "DELETE FROM personal_episode_summaries_v1
             WHERE term_id = ?1 AND campus_code = ?2 AND section_index = ?3
               AND run_id = ?4 AND episode_id = ?5",
            params![
                identity.section_key.term().as_str(),
                identity.section_key.campus().as_str(),
                identity.section_key.index().as_str(),
                identity.run_id.to_string(),
                identity.episode_id.trace_id().to_string(),
            ],
        )?;
        Ok(changed != 0)
    }

    pub fn delete_episode_action(&mut self, action_id: TraceId) -> PersonalStateResult<bool> {
        Ok(self.connection.execute(
            "DELETE FROM personal_episode_actions_v1 WHERE action_id = ?1",
            [action_id.to_string()],
        )? != 0)
    }

    pub fn consistent_read<T>(
        &self,
        operation: impl FnOnce(&Self) -> PersonalStateResult<T>,
    ) -> PersonalStateResult<T> {
        let transaction = self.connection.unchecked_transaction()?;
        let value = operation(self)?;
        transaction.commit()?;
        Ok(value)
    }

    /// Reads a standalone snapshot in its own read transaction.
    pub fn snapshot(&self, page: PageRequest) -> PersonalStateResult<PersonalStateSnapshot> {
        self.consistent_read(|store| store.snapshot_in_read(page))
    }

    /// Reads personal state within the caller's transaction.
    ///
    /// Inside [`Self::consistent_read`], combine this with
    /// [`Self::current_filters_raw_snapshot`] and [`Self::saved_view_raw_snapshot`]
    /// to read revisions and raw JSON from the same SQLite snapshot without a
    /// nested `BEGIN`. Use [`Self::snapshot`] for standalone reads.
    pub fn snapshot_in_read(
        &self,
        page: PageRequest,
    ) -> PersonalStateResult<PersonalStateSnapshot> {
        Ok(PersonalStateSnapshot {
            state_revision: self.user_state_revision()?,
            settings: self.settings()?,
            current_filters: self.current_filters()?,
            saved_views: self.saved_views()?,
            selected_sections: self.selected_sections()?,
            desired_watches: self.desired_watches()?,
            episode_history: self.episode_history(&HistoryFilter::default(), page)?,
            active_watch_count: 0,
        })
    }

    /// Row counts for every allowlisted personal table.
    ///
    /// One statement, deliberately: eight separate `COUNT(*)`s can straddle a
    /// concurrent Full Reset and add up to a state that never existed, but
    /// wrapping them in a transaction here would break composition -- a caller
    /// that already holds [`Self::consistent_read`] would hit "cannot start a
    /// transaction within a transaction". A single SELECT gets the snapshot
    /// from the statement itself and nests safely.
    pub fn personal_table_counts(&self) -> PersonalStateResult<PersonalTableCounts> {
        let counts = self.connection.query_row(
            "SELECT
                 (SELECT COUNT(*) FROM personal_settings_v1),
                 (SELECT COUNT(*) FROM personal_current_filters_v1),
                 (SELECT COUNT(*) FROM personal_saved_views_v1),
                 (SELECT COUNT(*) FROM personal_selected_sections_v1),
                 (SELECT COUNT(*) FROM personal_desired_watches_v1),
                 (SELECT COUNT(*) FROM personal_desired_watch_receipts_v1) +
                 (SELECT COUNT(*) FROM personal_desired_watch_batch_receipts_v1),
                 (SELECT COUNT(*) FROM personal_episode_summaries_v1),
                 (SELECT COUNT(*) FROM personal_episode_actions_v1)",
            [],
            |row| {
                Ok([
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ])
            },
        )?;
        Ok(PersonalTableCounts {
            settings: nonnegative_i64_to_u64(counts[0])?,
            current_filters: nonnegative_i64_to_u64(counts[1])?,
            saved_views: nonnegative_i64_to_u64(counts[2])?,
            selected_sections: nonnegative_i64_to_u64(counts[3])?,
            desired_watches: nonnegative_i64_to_u64(counts[4])?,
            desired_watch_receipts: nonnegative_i64_to_u64(counts[5])?,
            episode_summaries: nonnegative_i64_to_u64(counts[6])?,
            episode_actions: nonnegative_i64_to_u64(counts[7])?,
        })
    }

    pub fn clear_personal_data(
        &mut self,
        expected_state_revision: UserStateRevision,
    ) -> PersonalStateResult<PersonalResetResult> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let actual_state_revision = transaction.query_row(
            "SELECT state_revision FROM personal_state_metadata_v1 WHERE singleton_id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        let actual_state_revision = nonnegative_i64_to_u64(actual_state_revision)?;
        if actual_state_revision != expected_state_revision.get() {
            return Err(PersonalStateError::UserStateRevisionConflict {
                expected: expected_state_revision.get(),
                actual: actual_state_revision,
            });
        }
        let next_state_revision = actual_state_revision
            .checked_add(1)
            .ok_or(PersonalStateError::RevisionOverflow)?;
        let deleted_episode_actions =
            transaction.execute("DELETE FROM personal_episode_actions_v1", [])?;
        let deleted_episode_summaries =
            transaction.execute("DELETE FROM personal_episode_summaries_v1", [])?;
        let deleted_saved_views = transaction.execute("DELETE FROM personal_saved_views_v1", [])?;
        let deleted_current_filters =
            transaction.execute("DELETE FROM personal_current_filters_v1", [])?;
        let deleted_selected_sections =
            transaction.execute("DELETE FROM personal_selected_sections_v1", [])?;
        let deleted_desired_watches =
            transaction.execute("DELETE FROM personal_desired_watches_v1", [])?;
        let deleted_single_desired_watch_receipts =
            transaction.execute("DELETE FROM personal_desired_watch_receipts_v1", [])?;
        let deleted_batch_desired_watch_receipts =
            transaction.execute("DELETE FROM personal_desired_watch_batch_receipts_v1", [])?;
        let deleted_desired_watch_receipts = deleted_single_desired_watch_receipts
            .checked_add(deleted_batch_desired_watch_receipts)
            .ok_or(PersonalStateError::StoredIntegerOutOfRange)?;
        let deleted_settings = transaction.execute("DELETE FROM personal_settings_v1", [])?;
        // Full Reset is the authority's generation barrier: bump the
        // generation and zero the two counters in the SAME transaction that
        // deletes the rows. Without the bump, a command issued before the
        // reset still carries a matching generation and would be admitted
        // afterwards. The actor incarnation is deliberately untouched -- it
        // orders frames, not data.
        transaction.execute(
            "UPDATE personal_state_metadata_v1
                SET state_revision = ?1,
                    desired_watch_authority_generation =
                        desired_watch_authority_generation + 1,
                    desired_watch_revision_counter = 0,
                    desired_watch_materialization_counter = 0
              WHERE singleton_id = 1",
            [u64_to_i64(next_state_revision)?],
        )?;
        transaction.commit()?;
        Ok(PersonalResetResult {
            state_revision: UserStateRevision::from_stored(next_state_revision),
            deleted_settings: deleted_settings as u64,
            deleted_current_filters: deleted_current_filters as u64,
            deleted_saved_views: deleted_saved_views as u64,
            deleted_selected_sections: deleted_selected_sections as u64,
            deleted_desired_watches: deleted_desired_watches as u64,
            deleted_desired_watch_receipts: deleted_desired_watch_receipts as u64,
            deleted_episode_summaries: deleted_episode_summaries as u64,
            deleted_episode_actions: deleted_episode_actions as u64,
        })
    }

    /// The configured `journal_size_limit` of this connection.
    pub fn wal_journal_size_limit_bytes(&self) -> PersonalStateResult<u64> {
        let limit = self
            .connection
            .pragma_query_value(None, "journal_size_limit", |row| row.get::<_, i64>(0))?;
        nonnegative_i64_to_u64(limit)
    }

    /// The transaction this connection is holding right now.
    pub fn transaction_state(&self) -> PersonalStateResult<PersonalTransactionState> {
        Ok(match self.connection.transaction_state(None::<&str>)? {
            rusqlite::TransactionState::None => PersonalTransactionState::None,
            rusqlite::TransactionState::Read => PersonalTransactionState::Read,
            rusqlite::TransactionState::Write => PersonalTransactionState::Write,
            _ => return Err(PersonalStateError::SqliteConfiguration("transaction_state")),
        })
    }

    /// Runs one WAL checkpoint through this connection.
    ///
    /// `Restart` and `Truncate` wait for other connections up to this
    /// connection's busy timeout. A report with `busy != 0` is not an error:
    /// it says another connection kept the checkpoint from finishing.
    pub fn checkpoint_wal(&self, mode: WalCheckpointMode) -> PersonalStateResult<WalCheckpoint> {
        let sql = format!("PRAGMA wal_checkpoint({})", mode.as_str());
        self.connection
            .query_row(&sql, [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(Into::into)
            .and_then(|(busy, log_frames, checkpointed_frames)| {
                Ok(WalCheckpoint {
                    busy: nonnegative_i64_to_u64(busy)?,
                    log_frames: nonnegative_i64_to_u64(log_frames)?,
                    checkpointed_frames: nonnegative_i64_to_u64(checkpointed_frames)?,
                })
            })
    }
}

fn load_settings(connection: &Connection) -> PersonalStateResult<StoredSettings> {
    let row = connection
        .query_row(
            "SELECT revision, settings_json FROM personal_settings_v1 WHERE singleton_id = 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((revision, settings_json)) = row else {
        return Ok(StoredSettings {
            revision: SettingsRevision::ZERO,
            value: LocalSettings::default(),
        });
    };
    let revision = nonnegative_i64_to_u64(revision)?;
    let value = serde_json::from_str::<LocalSettings>(&settings_json)?;
    value.validate()?;
    Ok(StoredSettings {
        revision: SettingsRevision::from_stored(revision),
        value,
    })
}

fn require_user_state_revision(
    connection: &Connection,
    expected: UserStateRevision,
) -> PersonalStateResult<()> {
    let actual = connection.query_row(
        "SELECT state_revision FROM personal_state_metadata_v1 WHERE singleton_id = 1",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    let actual = nonnegative_i64_to_u64(actual)?;
    if actual != expected.get() {
        return Err(PersonalStateError::UserStateRevisionConflict {
            expected: expected.get(),
            actual,
        });
    }
    Ok(())
}

fn validate_selection(sections: &[SectionKey]) -> PersonalStateResult<()> {
    if sections.len() > MAX_SELECTED_SECTIONS {
        return Err(PersonalStateError::SelectionLimitExceeded {
            maximum: MAX_SELECTED_SECTIONS,
        });
    }
    let mut unique = BTreeSet::new();
    for section in sections {
        if !unique.insert(section.clone()) {
            return Err(PersonalStateError::DuplicateSelection(section.clone()));
        }
    }
    Ok(())
}

fn replace_selection(
    transaction: &Transaction<'_>,
    sections: &[SectionKey],
) -> PersonalStateResult<()> {
    transaction.execute("DELETE FROM personal_selected_sections_v1", [])?;
    let mut statement = transaction.prepare(
        "INSERT INTO personal_selected_sections_v1(
            position, term_id, campus_code, section_index
         ) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (position, section) in sections.iter().enumerate() {
        statement.execute(params![
            i64::try_from(position).map_err(|_| PersonalStateError::StoredIntegerOutOfRange)?,
            section.term().as_str(),
            section.campus().as_str(),
            section.index().as_str(),
        ])?;
    }
    Ok(())
}

fn load_selected_sections(connection: &Connection) -> PersonalStateResult<Vec<SectionKey>> {
    let mut statement = connection.prepare(
        "SELECT term_id, campus_code, section_index
         FROM personal_selected_sections_v1
         ORDER BY position",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    rows.map(|row| {
        let (term, campus, section_index) = row?;
        SectionKey::try_new(&term, &campus, &section_index).map_err(Into::into)
    })
    .collect()
}

fn load_desired_watches(connection: &Connection) -> PersonalStateResult<Vec<DesiredWatch>> {
    let mut statement = connection.prepare(
        "SELECT term_id, campus_code, section_index, policy_json
         FROM personal_desired_watches_v1
         WHERE desired = 1
         ORDER BY term_id, campus_code, section_index",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    rows.map(|row| {
        let (term, campus, section_index, policy_json) = row?;
        Ok(DesiredWatch {
            section: SectionKey::try_new(&term, &campus, &section_index)?,
            policy: serde_json::from_str::<WatchPolicyV1>(&policy_json)?,
        })
    })
    .collect()
}

fn load_desired_watch_counters(
    connection: &Connection,
) -> PersonalStateResult<DesiredWatchCounters> {
    connection
        .query_row(
            "SELECT desired_watch_authority_generation,
                    desired_watch_revision_counter,
                    desired_watch_materialization_counter,
                    desired_watch_actor_incarnation
             FROM personal_state_metadata_v1
             WHERE singleton_id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .map_err(PersonalStateError::from)
        .and_then(|(generation, revision, materialization, incarnation)| {
            Ok(DesiredWatchCounters {
                authority_generation: nonnegative_i64_to_u64(generation)?,
                revision_counter: nonnegative_i64_to_u64(revision)?,
                materialization_counter: nonnegative_i64_to_u64(materialization)?,
                actor_incarnation: nonnegative_i64_to_u64(incarnation)?,
            })
        })
}

fn load_desired_watch_entries(
    connection: &Connection,
) -> PersonalStateResult<Vec<DesiredWatchEntry>> {
    let mut statement = connection.prepare(
        "SELECT term_id, campus_code, section_index, desired, policy_json,
                revision, materialization_epoch
         FROM personal_desired_watches_v1
         ORDER BY term_id, campus_code, section_index",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;
    rows.map(|row| {
        let (term, campus, index, desired, policy_json, revision, epoch) = row?;
        // The table CHECK already ties policy presence to `desired`; a
        // mismatch here would mean the file was edited outside this crate.
        let policy = match (desired, policy_json) {
            (1, Some(policy_json)) => Some(serde_json::from_str::<WatchPolicyV1>(&policy_json)?),
            (0, None) => None,
            _ => {
                return Err(PersonalStateError::InvalidStoredValue {
                    table: "personal_desired_watches_v1",
                    field: "policy_json",
                });
            }
        };
        Ok(DesiredWatchEntry {
            section: SectionKey::try_new(&term, &campus, &index)?,
            policy,
            revision: nonnegative_i64_to_u64(revision)?,
            materialization_epoch: nonnegative_i64_to_u64(epoch)?,
        })
    })
    .collect()
}

/// One desired-watch row as the CAS needs to see it.
struct DesiredWatchRow {
    desired: bool,
    revision: u64,
    materialization_epoch: u64,
}

fn load_desired_watch_row(
    connection: &Connection,
    section: &SectionKey,
) -> PersonalStateResult<Option<DesiredWatchRow>> {
    let row = connection
        .query_row(
            "SELECT desired, revision, materialization_epoch
             FROM personal_desired_watches_v1
             WHERE term_id = ?1 AND campus_code = ?2 AND section_index = ?3",
            params![
                section.term().as_str(),
                section.campus().as_str(),
                section.index().as_str(),
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(desired, revision, epoch)| {
        Ok(DesiredWatchRow {
            desired: desired != 0,
            revision: nonnegative_i64_to_u64(revision)?,
            materialization_epoch: nonnegative_i64_to_u64(epoch)?,
        })
    })
    .transpose()
}

/// Tombstones are excluded: they are revision history, not consumed slots.
fn desired_watch_count(connection: &Connection) -> PersonalStateResult<u64> {
    let count = connection.query_row(
        "SELECT COUNT(*) FROM personal_desired_watches_v1 WHERE desired = 1",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    nonnegative_i64_to_u64(count)
}

fn load_desired_watch_receipt(
    connection: &Connection,
    authority_generation: u64,
    mutation_id: TraceId,
) -> PersonalStateResult<Option<DesiredWatchReceipt>> {
    let row = connection
        .query_row(
            "SELECT term_id, campus_code, section_index, fingerprint, outcome_json
             FROM personal_desired_watch_receipts_v1
             WHERE authority_generation = ?1 AND mutation_id = ?2",
            params![u64_to_i64(authority_generation)?, mutation_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    row.map(|(term, campus, index, fingerprint, outcome_json)| {
        Ok(DesiredWatchReceipt {
            section: SectionKey::try_new(&term, &campus, &index)?,
            fingerprint,
            outcome: serde_json::from_str::<DesiredWatchReceiptOutcome>(&outcome_json)?,
        })
    })
    .transpose()
}

struct DesiredWatchBatchReceipt {
    fingerprint: String,
    outcome: DesiredWatchBatchReceiptOutcome,
}

fn load_desired_watch_batch_receipt(
    connection: &Connection,
    authority_generation: u64,
    mutation_id: TraceId,
) -> PersonalStateResult<Option<DesiredWatchBatchReceipt>> {
    let row = connection
        .query_row(
            "SELECT fingerprint, outcome_json
             FROM personal_desired_watch_batch_receipts_v1
             WHERE authority_generation = ?1 AND mutation_id = ?2",
            params![u64_to_i64(authority_generation)?, mutation_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    row.map(|(fingerprint, outcome_json)| {
        Ok(DesiredWatchBatchReceipt {
            fingerprint,
            outcome: serde_json::from_str(&outcome_json)?,
        })
    })
    .transpose()
}

/// True when writing `desired` over `existing` grows the removal history.
/// Overwriting a tombstone with another tombstone does not, and neither does
/// any write that leaves the section desired.
fn adds_a_tombstone(existing: Option<&DesiredWatchRow>, desired: bool) -> bool {
    !desired && !existing.is_some_and(|row| !row.desired)
}

fn desired_watch_budget_within(connection: &Connection) -> PersonalStateResult<DesiredWatchBudget> {
    let counts = connection.query_row(
        "SELECT
             (SELECT COUNT(*) FROM personal_desired_watches_v1 WHERE desired = 0),
             (SELECT COUNT(*) FROM personal_desired_watch_receipts_v1) +
             (SELECT COUNT(*) FROM personal_desired_watch_batch_receipts_v1)",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    Ok(DesiredWatchBudget {
        tombstones: nonnegative_i64_to_u64(counts.0)?,
        receipts: nonnegative_i64_to_u64(counts.1)?,
    })
}

/// Records a terminal rejection and commits the transaction. The ledger row
/// is the only thing written: the desired row and the counters are untouched,
/// because nothing about the authority changed -- only the answer this id
/// will get from now on.
fn record_terminal_rejection(
    transaction: Transaction<'_>,
    counters: &DesiredWatchCounters,
    command: &DesiredWatchCommand,
    fingerprint: &str,
    outcome: DesiredWatchReceiptOutcome,
) -> PersonalStateResult<DesiredWatchMutationOutcome> {
    write_desired_watch_receipt(
        &transaction,
        counters.authority_generation,
        command,
        fingerprint,
        outcome,
    )?;
    transaction.commit()?;
    Ok(outcome.into())
}

fn write_desired_watch_receipt(
    transaction: &Transaction<'_>,
    authority_generation: u64,
    command: &DesiredWatchCommand,
    fingerprint: &str,
    outcome: DesiredWatchReceiptOutcome,
) -> PersonalStateResult<()> {
    transaction.execute(
        "INSERT INTO personal_desired_watch_receipts_v1(
             authority_generation, mutation_id, term_id, campus_code,
             section_index, fingerprint, outcome_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            u64_to_i64(authority_generation)?,
            command.mutation_id.to_string(),
            command.section.term().as_str(),
            command.section.campus().as_str(),
            command.section.index().as_str(),
            fingerprint,
            serde_json::to_string(&outcome)?,
        ],
    )?;
    Ok(())
}

fn write_desired_watch_batch_receipt(
    transaction: &Transaction<'_>,
    authority_generation: u64,
    mutation_id: TraceId,
    fingerprint: &str,
    outcome: &DesiredWatchBatchReceiptOutcome,
) -> PersonalStateResult<()> {
    transaction.execute(
        "INSERT INTO personal_desired_watch_batch_receipts_v1(
             authority_generation, mutation_id, fingerprint, outcome_json
         ) VALUES (?1, ?2, ?3, ?4)",
        params![
            u64_to_i64(authority_generation)?,
            mutation_id.to_string(),
            fingerprint,
            serde_json::to_string(outcome)?,
        ],
    )?;
    Ok(())
}

/// Writes the row and advances the counters. The revision always advances;
/// the materialization epoch advances only when the `desired` VALUE changes,
/// or when there is no previous epoch to keep -- the difference between
/// adjusting a watch and restarting it.
fn apply_desired_watch_write(
    transaction: &Transaction<'_>,
    section: &SectionKey,
    policy_json: Option<&str>,
    existing: Option<&DesiredWatchRow>,
    counters: &DesiredWatchCounters,
) -> PersonalStateResult<DesiredWatchCommitted> {
    let desired = policy_json.is_some();
    let revision = next_counter(counters.revision_counter)?;
    let (materialization_epoch, epoch_changed) = match existing {
        Some(row) if row.desired == desired => (row.materialization_epoch, false),
        _ => (next_counter(counters.materialization_counter)?, true),
    };
    transaction.execute(
        "INSERT INTO personal_desired_watches_v1(
             term_id, campus_code, section_index, desired, policy_json,
             revision, materialization_epoch
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(term_id, campus_code, section_index) DO UPDATE SET
             desired = excluded.desired,
             policy_json = excluded.policy_json,
             revision = excluded.revision,
             materialization_epoch = excluded.materialization_epoch",
        params![
            section.term().as_str(),
            section.campus().as_str(),
            section.index().as_str(),
            i64::from(desired),
            policy_json,
            u64_to_i64(revision)?,
            u64_to_i64(materialization_epoch)?,
        ],
    )?;
    let materialization_counter = if epoch_changed {
        materialization_epoch
    } else {
        counters.materialization_counter
    };
    transaction.execute(
        "UPDATE personal_state_metadata_v1
            SET desired_watch_revision_counter = ?1,
                desired_watch_materialization_counter = ?2
          WHERE singleton_id = 1",
        params![u64_to_i64(revision)?, u64_to_i64(materialization_counter)?],
    )?;
    Ok(DesiredWatchCommitted {
        revision,
        materialization_epoch,
        epoch_changed,
    })
}

/// A stable digest of everything a retry has to present identically, and a
/// PERSISTED format: it is compared against rows written by earlier builds,
/// so the preimage below is a contract rather than an implementation detail.
///
/// The generation is not in it -- that is the other half of the ledger key.
/// Nothing about the caller is in it either: a system retirement has its own
/// entry point and is never receipted, so there is no provenance to
/// distinguish here. The NUL separators keep the three section fields from
/// running together.
fn command_fingerprint(command: &DesiredWatchCommand, policy_json: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(command.section.term().as_str().as_bytes());
    hasher.update([0]);
    hasher.update(command.section.campus().as_str().as_bytes());
    hasher.update([0]);
    hasher.update(command.section.index().as_str().as_bytes());
    hasher.update([0]);
    hasher.update(command.based_on_revision.to_be_bytes());
    hasher.update([u8::from(command.desired())]);
    hasher.update(policy_json.unwrap_or("").as_bytes());
    format!("{:x}", hasher.finalize())
}

fn batch_command_fingerprint(
    commands: &[DesiredWatchBatchCommand],
    policy_json: &[Option<String>],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update((commands.len() as u64).to_be_bytes());
    for (command, policy_json) in commands.iter().zip(policy_json) {
        hasher.update(command.section.term().as_str().as_bytes());
        hasher.update([0]);
        hasher.update(command.section.campus().as_str().as_bytes());
        hasher.update([0]);
        hasher.update(command.section.index().as_str().as_bytes());
        hasher.update([0]);
        hasher.update(command.based_on_revision.to_be_bytes());
        hasher.update([u8::from(command.desired())]);
        hasher.update(policy_json.as_deref().unwrap_or("").as_bytes());
        hasher.update([0xff]);
    }
    format!("{:x}", hasher.finalize())
}

fn batch_decision_from_receipt(
    outcome: DesiredWatchBatchReceiptOutcome,
) -> DesiredWatchBatchDecision {
    let outcome = match outcome {
        DesiredWatchBatchReceiptOutcome::Committed { committed } => {
            DesiredWatchBatchOutcome::Committed(committed)
        }
        DesiredWatchBatchReceiptOutcome::StaleRevision { current } => {
            DesiredWatchBatchOutcome::StaleRevision { current }
        }
        DesiredWatchBatchReceiptOutcome::LimitExceeded { maximum } => {
            DesiredWatchBatchOutcome::LimitExceeded { maximum }
        }
    };
    DesiredWatchBatchDecision {
        replayed: true,
        outcome,
    }
}

/// Advances one authority counter. Exhaustion is a real end state rather
/// than something to wrap silently: these values are compared as JavaScript
/// numbers on the other side of the wire.
fn next_counter(current: u64) -> PersonalStateResult<u64> {
    let next = current
        .checked_add(1)
        .filter(|next| *next <= MAX_SAFE_INTEGER)
        .ok_or(PersonalStateError::DesiredWatchCounterExhausted)?;
    Ok(next)
}

fn episode_summary_exists(
    connection: &Connection,
    identity: &EpisodeHistoryIdentity,
) -> PersonalStateResult<bool> {
    connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM personal_episode_summaries_v1
                WHERE term_id = ?1 AND campus_code = ?2 AND section_index = ?3
                  AND run_id = ?4 AND episode_id = ?5
             )",
            params![
                identity.section_key.term().as_str(),
                identity.section_key.campus().as_str(),
                identity.section_key.index().as_str(),
                identity.run_id.to_string(),
                identity.episode_id.trace_id().to_string(),
            ],
            |row| row.get(0),
        )
        .map_err(Into::into)
}

fn load_action_by_id(
    connection: &Connection,
    action_id: TraceId,
) -> PersonalStateResult<Option<EpisodeActionRecord>> {
    let raw = connection
        .query_row(
            "SELECT action_id, term_id, campus_code, section_index, run_id, episode_id,
                    action_kind, occurred_at_ms
             FROM personal_episode_actions_v1 WHERE action_id = ?1",
            [action_id.to_string()],
            |row| {
                Ok(RawAction {
                    action_id: row.get(0)?,
                    term: row.get(1)?,
                    campus: row.get(2)?,
                    section_index: row.get(3)?,
                    run_id: row.get(4)?,
                    episode_id: row.get(5)?,
                    kind: row.get(6)?,
                    occurred_at_ms: row.get(7)?,
                })
            },
        )
        .optional()?;
    raw.map(parse_action).transpose()
}

struct HistoryQuery {
    where_sql: String,
    params: Vec<SqlValue>,
}

fn build_history_filter(alias: &str, filter: &HistoryFilter, summaries: bool) -> HistoryQuery {
    let mut clauses = Vec::new();
    let mut params = Vec::new();
    if let Some(section) = &filter.section_key {
        clauses.push(format!(
            "{alias}.term_id = ? AND {alias}.campus_code = ? AND {alias}.section_index = ?"
        ));
        params.push(SqlValue::Text(section.term().as_str().to_owned()));
        params.push(SqlValue::Text(section.campus().as_str().to_owned()));
        params.push(SqlValue::Text(section.index().as_str().to_owned()));
    }
    if let Some(run_id) = filter.run_id {
        clauses.push(format!("{alias}.run_id = ?"));
        params.push(SqlValue::Text(run_id.to_string()));
    }
    if let Some(episode_id) = filter.episode_id {
        clauses.push(format!("{alias}.episode_id = ?"));
        params.push(SqlValue::Text(episode_id.trace_id().to_string()));
    }
    if let Some(kind) = filter.action_kind {
        if summaries {
            clauses.push(format!(
                "EXISTS (SELECT 1 FROM personal_episode_actions_v1 AS filtered_action
                 WHERE filtered_action.term_id = {alias}.term_id
                   AND filtered_action.campus_code = {alias}.campus_code
                   AND filtered_action.section_index = {alias}.section_index
                   AND filtered_action.run_id = {alias}.run_id
                   AND filtered_action.episode_id = {alias}.episode_id
                   AND filtered_action.action_kind = ?)"
            ));
        } else {
            clauses.push(format!("{alias}.action_kind = ?"));
        }
        params.push(SqlValue::Text(kind.wire_name().to_owned()));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    HistoryQuery { where_sql, params }
}

struct RawSummary {
    term: String,
    campus: String,
    section_index: String,
    run_id: String,
    episode_id: String,
    state: String,
    mode: String,
    first_observed_at_ms: i64,
    last_observed_at_ms: i64,
    acknowledged_at_ms: Option<i64>,
    timed_out_at_ms: Option<i64>,
    closed_at_ms: Option<i64>,
    disposition_json: Option<String>,
    audible_count: i64,
    observation_count: i64,
    last_observation_id: String,
    action_count: i64,
}

fn parse_summary(raw: RawSummary) -> PersonalStateResult<EpisodeHistorySummary> {
    let observation_count = std::num::NonZeroU64::new(nonnegative_i64_to_u64(
        raw.observation_count,
    )?)
    .ok_or(PersonalStateError::InvalidStoredValue {
        table: "personal_episode_summaries_v1",
        field: "observation_count",
    })?;
    let summary = EpisodeHistorySummary {
        identity: parse_identity(
            raw.term,
            raw.campus,
            raw.section_index,
            raw.run_id,
            raw.episode_id,
        )?,
        state: parse_episode_state(&raw.state)?,
        mode: parse_notification_mode(&raw.mode)?,
        first_observed_at: UnixMillis::try_from(raw.first_observed_at_ms)?,
        last_observed_at: UnixMillis::try_from(raw.last_observed_at_ms)?,
        acknowledged_at: raw
            .acknowledged_at_ms
            .map(UnixMillis::try_from)
            .transpose()?,
        timed_out_at: raw.timed_out_at_ms.map(UnixMillis::try_from).transpose()?,
        closed_at: raw.closed_at_ms.map(UnixMillis::try_from).transpose()?,
        disposition: raw
            .disposition_json
            .map(|value| serde_json::from_str::<EpisodeDisposition>(&value))
            .transpose()?,
        audible_count: nonnegative_i64_to_u64(raw.audible_count)?,
        observation_count,
        last_observation_id: TraceId::from_str(&raw.last_observation_id)?,
        action_count: nonnegative_i64_to_u64(raw.action_count)?,
    };
    EpisodeSummaryInput {
        identity: summary.identity.clone(),
        state: summary.state,
        mode: summary.mode,
        first_observed_at: summary.first_observed_at,
        last_observed_at: summary.last_observed_at,
        acknowledged_at: summary.acknowledged_at,
        timed_out_at: summary.timed_out_at,
        closed_at: summary.closed_at,
        disposition: summary.disposition,
        audible_count: summary.audible_count,
        observation_count: summary.observation_count,
        last_observation_id: summary.last_observation_id,
    }
    .validate()?;
    Ok(summary)
}

struct RawAction {
    action_id: String,
    term: String,
    campus: String,
    section_index: String,
    run_id: String,
    episode_id: String,
    kind: String,
    occurred_at_ms: i64,
}

fn parse_action(raw: RawAction) -> PersonalStateResult<EpisodeActionRecord> {
    let kind =
        EpisodeActionKind::from_wire(&raw.kind).ok_or(PersonalStateError::InvalidStoredValue {
            table: "personal_episode_actions_v1",
            field: "action_kind",
        })?;
    Ok(EpisodeActionRecord {
        action_id: TraceId::from_str(&raw.action_id)?,
        identity: parse_identity(
            raw.term,
            raw.campus,
            raw.section_index,
            raw.run_id,
            raw.episode_id,
        )?,
        kind,
        occurred_at: UnixMillis::try_from(raw.occurred_at_ms)?,
    })
}

fn parse_identity(
    term: String,
    campus: String,
    section_index: String,
    run_id: String,
    episode_id: String,
) -> PersonalStateResult<EpisodeHistoryIdentity> {
    Ok(EpisodeHistoryIdentity::new(
        SectionKey::try_new(&term, &campus, &section_index)?,
        TraceId::from_str(&run_id)?,
        OpenEpisodeId::from(TraceId::from_str(&episode_id)?),
    ))
}

fn episode_state_wire(state: OpenEpisodeState) -> &'static str {
    match state {
        OpenEpisodeState::Unacknowledged => "UNACKNOWLEDGED",
        OpenEpisodeState::Acknowledged => "ACKNOWLEDGED",
        OpenEpisodeState::TimedOut => "TIMED_OUT",
        OpenEpisodeState::Closed => "CLOSED",
    }
}

fn parse_episode_state(value: &str) -> PersonalStateResult<OpenEpisodeState> {
    match value {
        "UNACKNOWLEDGED" => Ok(OpenEpisodeState::Unacknowledged),
        "ACKNOWLEDGED" => Ok(OpenEpisodeState::Acknowledged),
        "TIMED_OUT" => Ok(OpenEpisodeState::TimedOut),
        "CLOSED" => Ok(OpenEpisodeState::Closed),
        _ => Err(PersonalStateError::InvalidStoredValue {
            table: "personal_episode_summaries_v1",
            field: "state",
        }),
    }
}

fn notification_mode_wire(mode: WatchNotificationMode) -> &'static str {
    match mode {
        WatchNotificationMode::OneShot => "ONE_SHOT",
        WatchNotificationMode::Continuous => "CONTINUOUS",
    }
}

fn parse_notification_mode(value: &str) -> PersonalStateResult<WatchNotificationMode> {
    match value {
        "ONE_SHOT" => Ok(WatchNotificationMode::OneShot),
        "CONTINUOUS" => Ok(WatchNotificationMode::Continuous),
        _ => Err(PersonalStateError::InvalidStoredValue {
            table: "personal_episode_summaries_v1",
            field: "mode",
        }),
    }
}

fn u64_to_i64(value: u64) -> PersonalStateResult<i64> {
    i64::try_from(value).map_err(|_| PersonalStateError::StoredIntegerOutOfRange)
}

fn nonnegative_i64_to_u64(value: i64) -> PersonalStateResult<u64> {
    u64::try_from(value).map_err(|_| PersonalStateError::StoredIntegerOutOfRange)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use bcsp_contracts::{FilterRequestV1, NormalizedFilterValuesV1};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::{CurrentFilters, CurrentFiltersRevision, FilterAssociation, LocaleOverride};

    fn trace(id: u16) -> TraceId {
        format!("00000000-0000-4000-8000-{id:012x}")
            .parse()
            .unwrap()
    }

    fn filters_for(term: &str) -> FilterRequestV1 {
        FilterRequestV1::new(NormalizedFilterValuesV1::for_term(term.try_into().unwrap()))
    }

    fn record_episode(
        store: &mut PersonalStateStore,
        section: &SectionKey,
        time_ms: u16,
    ) -> PersonalStateResult<()> {
        let observed_at = UnixMillis::try_from(i64::from(time_ms))?;
        store.upsert_episode_summary(&EpisodeSummaryInput {
            identity: EpisodeHistoryIdentity::new(section.clone(), trace(1), trace(time_ms).into()),
            state: OpenEpisodeState::Unacknowledged,
            mode: WatchNotificationMode::OneShot,
            first_observed_at: observed_at,
            last_observed_at: observed_at,
            acknowledged_at: None,
            timed_out_at: None,
            closed_at: None,
            disposition: None,
            audible_count: 0,
            observation_count: NonZeroU64::MIN,
            last_observation_id: trace(time_ms + 1),
        })
    }

    #[test]
    fn populated_snapshot_matches_snapshot_in_read() -> PersonalStateResult<()> {
        let directory = TempDir::new().unwrap();
        let mut store = PersonalStateStore::open(directory.path().join("personal.sqlite"))?;
        let revision = store.user_state_revision()?;
        let settings = store.compare_and_swap_settings(
            revision,
            SettingsRevision::ZERO,
            &LocalSettings {
                locale_override: LocaleOverride::ZhCn,
                ..LocalSettings::default()
            },
        )?;
        let view = store.create_saved_view(
            revision,
            CurrentFiltersRevision::ZERO,
            "Fall",
            &filters_for("92026"),
            UnixMillis::try_from(1_000)?,
        )?;
        let selected = SectionKey::try_new("92026", "NB", "12345")?;
        store.add_selected_section(revision, selected.clone())?;
        let watch = DesiredWatch {
            section: SectionKey::try_new("92026", "NB", "23456")?,
            policy: WatchPolicyV1::default(),
        };
        let outcome = store.commit_desired_watch_mutation(&DesiredWatchCommand {
            section: watch.section.clone(),
            policy: Some(watch.policy.clone()),
            based_on_revision: 0,
            authority_generation: 1,
            mutation_id: trace(2),
        })?;
        assert!(matches!(outcome, DesiredWatchMutationOutcome::Committed(_)));
        for time_ms in [1_000, 2_000, 3_000, 4_000] {
            record_episode(&mut store, &selected, time_ms)?;
        }

        let page = PageRequest::try_new(2, 1)?;
        let snapshot = store.snapshot(page)?;
        assert_eq!(store.transaction_state()?, PersonalTransactionState::None);
        assert_eq!(snapshot.state_revision, revision);
        assert_eq!(snapshot.settings, settings);
        assert_eq!(snapshot.current_filters, view.current_filters);
        assert_eq!(snapshot.saved_views, [view.definition]);
        assert_eq!(snapshot.selected_sections, [selected]);
        assert_eq!(snapshot.desired_watches, [watch]);
        assert_eq!(snapshot.active_watch_count, 0);
        let history = &snapshot.episode_history;
        assert_eq!(history.total, 4);
        assert_eq!(history.offset, page.offset);
        assert_eq!(history.limit, page.limit);
        assert_eq!(history.items.len(), 1);
        assert_eq!(history.items[0].last_observed_at.get(), 2_000);

        let composed = store.consistent_read(|store| store.snapshot_in_read(page))?;
        assert_eq!(composed, snapshot);
        assert_eq!(store.transaction_state()?, PersonalTransactionState::None);

        let nested = store.consistent_read(|store| {
            store.user_state_revision()?;
            store.snapshot(page)
        });
        assert!(
            matches!(nested, Err(PersonalStateError::Sqlite(_))),
            "{nested:?}"
        );
        assert_eq!(store.transaction_state()?, PersonalTransactionState::None);
        Ok(())
    }

    #[test]
    fn snapshot_and_raw_filters_share_the_pre_reset_wal_snapshot() -> PersonalStateResult<()> {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("personal.sqlite");
        let mut writer = PersonalStateStore::open(&path)?;
        let reader = PersonalStateStore::open(&path)?;
        let revision = writer.user_state_revision()?;
        let view_id = trace(3);
        // Sparse V2 records decode to current filter requests. The raw reads
        // must return the original envelopes, including their distinct terms.
        let legacy = |term: &str| {
            json!({
                "codecVersion": 1,
                "schemaVersion": 2,
                "fields": {"FLT-C01": term}
            })
        };
        let current_raw = legacy("12027");
        let view_raw = legacy("92026");
        writer.connection.execute(
            "INSERT INTO personal_current_filters_v1
                 (singleton_id, revision, has_value, association_json, schema_version, snapshot_json)
             VALUES (1, 7, 1, ?1, 2, ?2)",
            params![
                serde_json::to_string(&FilterAssociation::Custom)?,
                current_raw.to_string()
            ],
        )?;
        writer.connection.execute(
            "INSERT INTO personal_saved_views_v1
                 (view_id, name, name_key, schema_version, revision, snapshot_json,
                  created_at_ms, updated_at_ms)
             VALUES (?1, 'Fall', 'fall', 2, 3, ?2, 1000, 1000)",
            params![view_id.to_string(), view_raw.to_string()],
        )?;

        let reset = reader.consistent_read(|store| {
            let snapshot = store.snapshot_in_read(PageRequest::DEFAULT)?;
            assert_eq!(store.transaction_state()?, PersonalTransactionState::Read);
            assert_eq!(snapshot.state_revision, revision);
            let current = &snapshot.current_filters;
            assert_eq!(current.state_revision, revision);
            assert_eq!(current.revision.get(), 7);
            assert_eq!(
                current.value,
                Some(CurrentFilters::new(
                    FilterAssociation::Custom,
                    filters_for("12027")
                ))
            );
            let [view] = snapshot.saved_views.as_slice() else {
                panic!("expected one saved view")
            };
            assert_eq!(view.id, view_id);
            assert_eq!(view.revision.get(), 3);
            assert_eq!(view.schema_version, 2);
            assert_eq!(view.content.filters(), Some(&filters_for("92026")));

            let reset = writer.clear_personal_data(revision)?;
            assert_eq!(
                store.current_filters_raw_snapshot()?,
                Some((current.revision, 2, current_raw))
            );
            assert_eq!(
                store.saved_view_raw_snapshot(view_id)?,
                Some((view.revision, view_raw))
            );
            Ok(reset)
        })?;
        assert_eq!(reader.transaction_state()?, PersonalTransactionState::None);
        let after = reader.snapshot(PageRequest::DEFAULT)?;
        assert_eq!(after.state_revision, reset.state_revision);
        assert_eq!(after.state_revision.get(), revision.get() + 1);
        assert_eq!(after.current_filters.state_revision, after.state_revision);
        assert_eq!(after.current_filters.revision, CurrentFiltersRevision::ZERO);
        assert!(after.current_filters.value.is_none());
        assert!(after.saved_views.is_empty());
        assert_eq!(reader.current_filters_raw_snapshot()?, None);
        assert_eq!(reader.saved_view_raw_snapshot(view_id)?, None);

        let checkpoint = writer.checkpoint_wal(WalCheckpointMode::Passive)?;
        assert_eq!(checkpoint.busy, 0, "{checkpoint:?}");
        assert!(checkpoint.log_frames > 0, "{checkpoint:?}");
        assert!(checkpoint.is_complete(), "{checkpoint:?}");
        Ok(())
    }

    #[test]
    fn snapshot_in_read_releases_the_transaction_on_invalid_page() -> PersonalStateResult<()> {
        let directory = TempDir::new().unwrap();
        let store = PersonalStateStore::open(directory.path().join("personal.sqlite"))?;
        let invalid = PageRequest {
            offset: 0,
            limit: 0,
        };
        let result = store.consistent_read(|store| store.snapshot_in_read(invalid));
        assert!(
            matches!(result, Err(PersonalStateError::InvalidPageLimit)),
            "{result:?}"
        );
        assert_eq!(store.transaction_state()?, PersonalTransactionState::None);
        Ok(())
    }
}
