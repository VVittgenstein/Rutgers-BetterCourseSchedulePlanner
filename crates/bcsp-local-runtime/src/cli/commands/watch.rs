use bcsp_contracts::{
    SectionKey, ServiceTermWindowV2, SystemTraceIdSource, TraceIdSource, WatchContinuousDurationV1,
    WatchNotificationMode, WatchPolicyV1,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{
    open::unique_keys,
    query::{Query, respond},
};
use crate::cli::{
    Invocation, Progress,
    args::{self, ParsedArgs},
    http::{Request, success_data},
    output::{CliError, CliErrorCode, Payload, Response},
    spec::CommandId,
};
use crate::{
    DesiredWatchBatchItemV1, DesiredWatchBatchMutationResultV1, DesiredWatchBatchMutationV1,
    DesiredWatchEntryV1, DesiredWatchFailureClassV1, DesiredWatchMutationResultV1,
    DesiredWatchMutationV1, DesiredWatchOutcomeV1, DesiredWatchStateV1,
    LOCAL_DESIRED_WATCH_BATCH_PATH, LOCAL_DESIRED_WATCH_CONTRACT_VERSION, LOCAL_DESIRED_WATCH_PATH,
};

const NOTE: &str = "RBCSP polls for open seats only while a web page is open or a command-line watch connection is active.";
pub(super) type Stamps = BTreeMap<SectionKey, (u64, u64)>;

pub(super) fn keys(
    args: &ParsedArgs,
    q: &mut Query<'_, '_>,
    p: &mut Progress<'_>,
) -> Result<Vec<SectionKey>, CliError> {
    let mut keys = Vec::new();
    for value in args
        .positional_values()
        .iter()
        .chain(args.values("--section"))
    {
        if let args::Value::SectionKey(key) = value {
            keys.push(key.key(q.term(&key.term, p)?));
        }
    }
    Ok(unique_keys(keys))
}

pub(super) fn require_watchable(
    keys: &[SectionKey],
    window: &ServiceTermWindowV2,
    code: CliErrorCode,
) -> Result<(), CliError> {
    for key in keys {
        if !window
            .visible_terms
            .iter()
            .any(|t| &t.term == key.term() && t.watchable)
        {
            return Err(CliError::cli(
                code,
                format!("Term {} is outside the watchable window.", key.term()),
            )
            .with_detail(json!({"section":key})));
        }
    }
    Ok(())
}

pub(super) fn read(
    q: &mut Query<'_, '_>,
    p: &mut Progress<'_>,
) -> Result<DesiredWatchStateV1, CliError> {
    let state: DesiredWatchStateV1 = q.client.get_data(LOCAL_DESIRED_WATCH_PATH, q.policy, p)?;
    if state.contract_version != LOCAL_DESIRED_WATCH_CONTRACT_VERSION {
        return Err(malformed());
    }
    Ok(state)
}
pub(super) fn row<'a>(
    state: &'a DesiredWatchStateV1,
    key: &SectionKey,
) -> Option<&'a DesiredWatchEntryV1> {
    state.entries.iter().find(|e| e.section == *key)
}

pub(super) fn status(
    entry: &DesiredWatchEntryV1,
    generation: u64,
    connections: u64,
) -> (&'static str, Option<&'static str>) {
    if connections == 0 {
        return ("NOT_RUNNING", Some("NO_WATCH_CONNECTION"));
    }
    if entry.pending_disarm {
        return ("STOPPING", Some("PENDING_DISARM"));
    }
    if entry.blocked_on_slot {
        return ("WAITING_FOR_SLOT", Some("BLOCKED_ON_SLOT"));
    }
    if let Some(failure) = entry.failure {
        return if failure.classification == DesiredWatchFailureClassV1::Permanent
            || !failure.retry_scheduled
        {
            ("FAILED", Some("MATERIALIZATION_FAILED"))
        } else {
            ("RETRYING", Some("RETRY_SCHEDULED"))
        };
    }
    if entry.policy.is_none() {
        return ("NOT_RUNNING", Some("REMOVED"));
    }
    if entry.materialized.as_ref().is_some_and(|m| {
        m.authority_generation == generation
            && m.revision == entry.revision
            && m.materialization_epoch == entry.materialization_epoch
            && Some(&m.policy) == entry.policy.as_ref()
    }) {
        ("RUNNING", None)
    } else {
        ("NOT_RUNNING", Some("NOT_MATERIALIZED"))
    }
}

fn list(
    state: &DesiredWatchStateV1,
    count: Option<u64>,
    full: bool,
    removed: bool,
    at: OffsetDateTime,
) -> Value {
    let entries: Vec<_> = state
        .entries
        .iter()
        .filter(|entry| removed || entry.policy.is_some())
        .map(|entry| {
            let (physical, reason) = match count {
                Some(count) => status(entry, state.authority_generation, count),
                None => ("NOT_RUNNING", Some("WATCH_CONNECTION_COUNT_UNKNOWN")),
            };
            let mut item = if full {
                json!(entry)
            } else {
                json!({
                    "section": entry.section.to_string(),
                    "policy": entry.policy,
                    "revision": entry.revision,
                    "failure": entry.failure,
                })
            };
            item["state"] = json!(physical);
            item["reason"] = json!(reason);
            item
        })
        .collect();
    let mut result = json!({
        "authorityGeneration": state.authority_generation,
        "readAt": at.format(&Rfc3339).unwrap(),
        "watchConnections": count,
        "entries": entries,
    });
    if count.is_none() {
        result["unknownFields"] = json!(["watchConnections"]);
    }
    result
}

#[derive(Clone, Copy)]
pub(super) enum Edit<'a> {
    Set(&'a WatchPolicyV1),
    Remove,
    Ensure { cleanup: bool },
    RemoveUnchanged(&'a Stamps),
}
impl Edit<'_> {
    pub(super) fn change(
        self,
        key: &SectionKey,
        state: &DesiredWatchStateV1,
    ) -> Option<DesiredWatchBatchItemV1> {
        let entry = row(state, key);
        let current = entry.and_then(|e| e.policy.as_ref());
        let revision = entry.map_or(0, |e| e.revision);
        let policy = match self {
            Self::Set(policy) => Some(policy.clone()),
            Self::Remove if current.is_some() => None,
            Self::Ensure { .. } if current.is_none() => Some(WatchPolicyV1::default()),
            Self::RemoveUnchanged(stamps)
                if current.is_some()
                    && stamps.get(key) == Some(&(state.authority_generation, revision)) =>
            {
                None
            }
            _ => return None,
        };
        Some(DesiredWatchBatchItemV1 {
            section: key.clone(),
            policy,
            based_on_revision: revision,
        })
    }
}

pub(super) struct Commit {
    pub state: DesiredWatchStateV1,
    pub changed: Stamps,
    replayed: bool,
}

fn mutation(
    state: &DesiredWatchStateV1,
    items: Vec<DesiredWatchBatchItemV1>,
    original: bool,
) -> Result<Request, CliError> {
    let mutation_id = SystemTraceIdSource.next_trace_id();
    let authority_generation = state.authority_generation;
    let contract_version = LOCAL_DESIRED_WATCH_CONTRACT_VERSION;
    let path = if items.len() == 1 {
        LOCAL_DESIRED_WATCH_PATH
    } else {
        LOCAL_DESIRED_WATCH_BATCH_PATH
    };
    let path = if original {
        format!("{path}?commitRevision=original")
    } else {
        path.to_owned()
    };
    if let [one] = items.as_slice() {
        Request::put_json(
            &path,
            &DesiredWatchMutationV1 {
                contract_version,
                authority_generation,
                mutation_id,
                section: one.section.clone(),
                policy: one.policy.clone(),
                based_on_revision: one.based_on_revision,
            },
        )
    } else {
        Request::put_json(
            &path,
            &DesiredWatchBatchMutationV1 {
                contract_version,
                authority_generation,
                mutation_id,
                items,
            },
        )
    }
}

fn malformed() -> CliError {
    CliError::cli(
        CliErrorCode::ResponseMalformed,
        "The desired-watch receipt does not match the submitted mutation.",
    )
}

/// The request bytes include the mutation ID, generation and every basedOnRevision.
#[derive(Clone)]
pub(super) struct PendingWrite {
    request: Request,
    generation: u64,
    changed_keys: Vec<SectionKey>,
    items: Vec<DesiredWatchBatchItemV1>,
    original: bool,
}

impl PendingWrite {
    pub(super) fn keys(&self) -> &[SectionKey] {
        &self.changed_keys
    }

    pub(super) fn send(
        &self,
        q: &mut Query<'_, '_>,
        p: &mut Progress<'_>,
    ) -> Result<Result<Commit, DesiredWatchOutcomeV1>, CliError> {
        let response = q.client.send(&self.request, q.policy, p)?;
        let (version, outcome, replayed, after, revisions): (_, _, _, _, Vec<_>) =
            if let [item] = self.items.as_slice() {
                let r: DesiredWatchMutationResultV1 = success_data(self.request.path(), &response)?;
                (
                    r.contract_version,
                    r.outcome,
                    r.replayed,
                    r.state,
                    r.committed
                        .into_iter()
                        .map(|c| (item.section.clone(), c.revision))
                        .collect(),
                )
            } else {
                let r: DesiredWatchBatchMutationResultV1 =
                    success_data(self.request.path(), &response)?;
                (
                    r.contract_version,
                    r.outcome,
                    r.replayed,
                    r.state,
                    r.committed
                        .unwrap_or_default()
                        .into_iter()
                        .map(|c| (c.section, c.revision))
                        .collect(),
                )
            };
        if version != LOCAL_DESIRED_WATCH_CONTRACT_VERSION
            || response.status != outcome.http_status()
        {
            return Err(malformed());
        }
        if outcome != DesiredWatchOutcomeV1::Committed {
            return Ok(Err(outcome));
        }
        let state = after.ok_or_else(malformed)?;
        let revisions: BTreeMap<_, _> = revisions.into_iter().collect();
        if revisions.len() != self.items.len()
            || !self
                .items
                .iter()
                .all(|i| revisions.contains_key(&i.section))
        {
            return Err(malformed());
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Source {
            #[serde(default)]
            original_commit_revisions: bool,
        }
        let confirmed = !self.original
            || serde_json::from_slice::<Source>(&response.body)
                .is_ok_and(|s| s.original_commit_revisions);
        let changed = self
            .changed_keys
            .iter()
            .map(|key| {
                (
                    key.clone(),
                    (self.generation, if confirmed { revisions[key] } else { 0 }),
                )
            })
            .collect();
        Ok(Ok(Commit {
            state,
            changed,
            replayed,
        }))
    }
}

pub(super) fn change(
    q: &mut Query<'_, '_>,
    p: &mut Progress<'_>,
    keys: &[SectionKey],
    edit: Edit<'_>,
    state: DesiredWatchStateV1,
) -> Result<Commit, CliError> {
    change_tracked(q, p, keys, edit, state, &mut None)
}

pub(super) fn change_tracked(
    q: &mut Query<'_, '_>,
    p: &mut Progress<'_>,
    keys: &[SectionKey],
    edit: Edit<'_>,
    mut state: DesiredWatchStateV1,
    pending: &mut Option<PendingWrite>,
) -> Result<Commit, CliError> {
    let mut stale_retries = 0;
    loop {
        let items: Vec<_> = keys.iter().filter_map(|k| edit.change(k, &state)).collect();
        if items.is_empty() {
            return Ok(Commit {
                state,
                changed: Stamps::new(),
                replayed: false,
            });
        }
        if items.len() > 255 {
            return Err(CliError::cli(
                CliErrorCode::LimitExceeded,
                "A single mutation accepts at most 255 sections.",
            ));
        }
        let original = matches!(edit, Edit::Ensure { cleanup: true });
        let changed_keys = items
            .iter()
            .filter(|i| {
                row(&state, &i.section).and_then(|e| e.policy.as_ref()) != i.policy.as_ref()
            })
            .map(|i| i.section.clone())
            .collect();
        let write = PendingWrite {
            request: mutation(&state, items.clone(), original)?,
            generation: state.authority_generation,
            changed_keys,
            items,
            original,
        };
        let mut full_retries = 0;
        loop {
            p.check_cancelled()?;
            q.client.instance().require_verified()?;
            *pending = Some(write.clone());
            let decision = write.send(q, p)?;
            *pending = None;
            let outcome = match decision {
                Ok(commit) => return Ok(commit),
                Err(outcome) => outcome,
            };
            let code = match outcome {
                DesiredWatchOutcomeV1::AuthorityFull if full_retries < 3 => {
                    full_retries += 1;
                    continue;
                }
                DesiredWatchOutcomeV1::StaleGeneration | DesiredWatchOutcomeV1::StaleRevision
                    if stale_retries < 3 =>
                {
                    stale_retries += 1;
                    state = read(q, p)?;
                    break;
                }
                DesiredWatchOutcomeV1::AuthorityFull => CliErrorCode::AuthorityFull,
                DesiredWatchOutcomeV1::StaleRevision => CliErrorCode::StaleRevision,
                DesiredWatchOutcomeV1::StaleGeneration => CliErrorCode::StaleGeneration,
                DesiredWatchOutcomeV1::MutationIdConflict => CliErrorCode::MutationIdConflict,
                DesiredWatchOutcomeV1::LimitExceeded => CliErrorCode::LimitExceeded,
                DesiredWatchOutcomeV1::Committed => unreachable!(),
            };
            return Err(CliError::cli(code,"The desired-watch authority refused the change.").with_http_status(outcome.http_status())
                .with_data(json!({"outcome":outcome,"staleRetries":stale_retries,"authorityFullRetries":full_retries})));
        }
    }
}

pub(super) fn run(call: &Invocation<'_>, p: &mut Progress<'_>) -> Response {
    let args = &call.args;
    respond(call, p, |q, p| {
        if matches!(args.spec().id, CommandId::WatchAdd | CommandId::WatchRemove) {
            q.client.instance().require_verified()?;
        }
        let keys = keys(args, q, p)?;
        let adding = args.spec().id == CommandId::WatchAdd;
        if adding {
            // Validate the whole batch before writing, even without a watch connection.
            require_watchable(&keys, q.term_window(p)?, CliErrorCode::TermOutOfRange)?;
        }
        let state = read(q, p)?;
        // Validate the record and installation again when reading the current
        // audience. A legacy host may serve the authority without a count.
        q.client.rediscover(p)?;
        let connections = q
            .client
            .instance()
            .facts()
            .map(|facts| facts.watch_connections);
        if args.spec().id == CommandId::WatchList {
            return Ok(Payload::array(
                list(
                    &state,
                    connections,
                    args.choice("--view") == "full",
                    args.flag("--include-removed"),
                    q.evaluate(),
                ),
                "entries",
            ));
        }
        let policy;
        let edit = if adding {
            let duration = match args.last("--continuous-duration") {
                Some(args::Value::Duration(d)) => {
                    WatchContinuousDurationV1::finite_seconds(d.as_secs())
                        .map_err(|e| args::usage("--continuous-duration", e.to_string()))?
                }
                _ => WatchContinuousDurationV1::Unlimited,
            };
            policy = WatchPolicyV1::new(
                if args.choice("--mode") == "continuous" {
                    WatchNotificationMode::Continuous
                } else {
                    WatchNotificationMode::OneShot
                },
                args.integer("--max-audible").try_into().map_err(|_| {
                    args::usage("--max-audible", "Expected a positive safe integer.")
                })?,
                duration,
            );
            Edit::Set(&policy)
        } else {
            Edit::Remove
        };
        let commit = change(q, p, &keys, edit, state)?;
        let items: Vec<_> = keys
            .iter()
            .map(|key| {
                let mut item =
                    json!({"section":key.to_string(),"changed":commit.changed.contains_key(key)});
                if adding && let Some(row) = row(&commit.state, key) {
                    let (s, r) = status(
                        row,
                        commit.state.authority_generation,
                        connections.expect("a verified writer has an instance report"),
                    );
                    item["revision"] = json!(row.revision);
                    item["state"] = json!(s);
                    item["reason"] = json!(r);
                }
                item
            })
            .collect();
        let mut result = json!({"outcome":"COMMITTED","items":items,"replayed":commit.replayed});
        if adding {
            result["note"] = json!(NOTE);
        }
        Ok(Payload::array(result, "items"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DesiredWatchFailureReasonV1, DesiredWatchFailureV1, DesiredWatchMaterializedV1};
    #[test]
    fn a_running_entry_needs_every_stamp_and_an_audience() {
        let policy = WatchPolicyV1::default();
        let mut entry = DesiredWatchEntryV1 {
            section: SectionKey::try_new("92026", "NB", "10001").unwrap(),
            policy: Some(policy.clone()),
            revision: 17,
            materialization_epoch: 8,
            materialized: Some(DesiredWatchMaterializedV1 {
                authority_generation: 3,
                revision: 17,
                materialization_epoch: 8,
                policy,
                active_watch_id: SystemTraceIdSource.next_trace_id().into(),
            }),
            pending_disarm: false,
            blocked_on_slot: false,
            failure: None,
        };
        assert_eq!(
            status(&entry, 3, 0),
            ("NOT_RUNNING", Some("NO_WATCH_CONNECTION"))
        );
        assert_eq!(status(&entry, 3, 1), ("RUNNING", None));
        for field in 0..4 {
            let mut mismatch = entry.clone();
            let stamp = mismatch.materialized.as_mut().unwrap();
            match field {
                0 => stamp.authority_generation += 1,
                1 => stamp.revision += 1,
                2 => stamp.materialization_epoch += 1,
                _ => stamp.policy.notification_mode = WatchNotificationMode::Continuous,
            };
            assert_eq!(status(&mismatch, 3, 1).0, "NOT_RUNNING");
        }
        entry.pending_disarm = true;
        assert_eq!(status(&entry, 3, 1).0, "STOPPING");
        entry.pending_disarm = false;
        entry.blocked_on_slot = true;
        assert_eq!(status(&entry, 3, 1).0, "WAITING_FOR_SLOT");
        entry.blocked_on_slot = false;
        entry.failure = Some(DesiredWatchFailureV1 {
            classification: DesiredWatchFailureClassV1::Transient,
            reason: DesiredWatchFailureReasonV1::TargetUnavailable,
            retry_scheduled: true,
        });
        assert_eq!(status(&entry, 3, 1).0, "RETRYING");
        entry.failure.as_mut().unwrap().classification = DesiredWatchFailureClassV1::Permanent;
        assert_eq!(status(&entry, 3, 1).0, "FAILED");
    }
}
