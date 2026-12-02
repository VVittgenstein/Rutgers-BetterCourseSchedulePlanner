use bcsp_application::PRODUCT_OPEN_BATCH_STATUS_PATH;
use bcsp_contracts::{
    ActiveWatchTargetV1, OpenBatchStatusV1, OpenFreshnessState, OpenState, SectionKey,
    SystemTraceIdSource, TraceId, TraceIdSource, WatchAlertTargetV1, WatchAudioDispositionV1,
    WatchClientCommandV1, WatchEpisodeTargetV1, WatchNotificationMode, WatchServerEventV1,
    WatchStopReason,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    thread,
    time::{Duration, Instant},
};
use time::OffsetDateTime;

use super::{
    open,
    query::{Query, respond},
    watch::{self, Edit, Stamps},
};
use crate::cli::{
    Invocation, Progress,
    args::{ParsedArgs, Value as Arg},
    output::{CliError, CliErrorCode, Payload, Response},
    spec::CommandId,
    ws::{Frame, POLL, SILENCE, Socket},
};
use crate::{DesiredWatchFailureClassV1, DesiredWatchStateV1, watch::ReceiptRequest};

const RECHECK: Duration = Duration::from_secs(15);
const MAX_BATCH_FRAMES: usize = 32;
const MAX_BATCH_TIME: Duration = Duration::from_millis(50);
const PANIC_CLEANUP_LIMIT: Duration = Duration::from_secs(1);

fn batch_has_capacity(frames: usize, elapsed: Duration) -> bool {
    frames < MAX_BATCH_FRAMES && (frames == 0 || elapsed < MAX_BATCH_TIME)
}

fn interrupted(reason: &str) -> CliError {
    CliError::cli(
        CliErrorCode::WaitInterrupted,
        format!("Watch interrupted: {reason}."),
    )
    .with_detail(json!({"kind":"INTERRUPTION","reason":reason}))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    state: OpenState,
    #[serde(with = "time::serde::rfc3339::option")]
    observed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    fresh_until: Option<OffsetDateTime>,
    observation_id: Option<TraceId>,
    source: &'static str,
    uncertainty: Option<bcsp_contracts::OpenUncertaintyReason>,
}
impl Observation {
    fn evaluated(&self, at: OffsetDateTime) -> Value {
        let mut value = json!(self);
        value["freshAtEvaluation"] = json!(self.fresh(at));
        value
    }

    fn live(o: &bcsp_contracts::OpenObservationV1) -> Self {
        Self {
            state: o.state,
            observed_at: Some(o.observed_at),
            fresh_until: Some(o.fresh_until),
            observation_id: Some(o.observation_id),
            source: "OPEN_OBSERVATION",
            uncertainty: None,
        }
    }
    fn fresh(&self, now: OffsetDateTime) -> bool {
        self.fresh_until.is_some_and(|at| at > now)
    }
}

#[derive(Default)]
struct ConnectionEvidence {
    last_server_frame_at: Option<Instant>,
    stamps_valid_until: Option<Instant>,
    covered_since: Option<Instant>,
    // Stamps may arrive before the first frame on this connection.
    awaiting_frame: Option<DesiredWatchStateV1>,
}

struct Monitor<'a> {
    call: &'a Invocation<'a>,
    keys: Vec<SectionKey>,
    events_only: bool,
    observe_until: Instant,
    last: BTreeMap<SectionKey, Observation>,
    ever_running: BTreeSet<SectionKey>,
    added: Stamps,
    added_state: Option<DesiredWatchStateV1>,
    pending: Option<watch::PendingWrite>,
    connected_once: bool,
    running: Duration,
    connection: ConnectionEvidence,
    reconnects: u64,
    events: u64,
}

impl<'a> Monitor<'a> {
    fn new(call: &'a Invocation<'a>, keys: Vec<SectionKey>) -> Self {
        Self {
            call,
            keys,
            events_only: call.args.spec().id == CommandId::WatchEvents,
            observe_until: call.deadline(),
            last: BTreeMap::new(),
            ever_running: BTreeSet::new(),
            added: Stamps::new(),
            added_state: None,
            pending: None,
            connected_once: false,
            running: Duration::ZERO,
            connection: ConnectionEvidence::default(),
            reconnects: 0,
            events: 0,
        }
    }

    fn account(&mut self, now: Instant) {
        if let (Some(start), Some(stamps_until), Some(frame)) = (
            self.connection.covered_since.take(),
            self.connection.stamps_valid_until,
            self.connection.last_server_frame_at,
        ) {
            self.running += now
                .min(stamps_until)
                .min(frame + SILENCE)
                .saturating_duration_since(start);
        }
    }

    fn timeout(&self, listening: bool) -> Result<Value, CliError> {
        if self.events_only {
            if !self.connected_once {
                return Err(CliError::cli(
                    CliErrorCode::InstanceUnreachable,
                    "The watch WebSocket connection could not be established.",
                ));
            }
            if !listening {
                return Err(interrupted("CONNECTION_LOST"));
            }
            Ok(json!({"result":"COMPLETED","events":self.events}))
        } else {
            Err(CliError::cli(
                CliErrorCode::WaitTimeout,
                "No fresh OPEN observation arrived within the time allowed.",
            ))
        }
    }

    fn opened(&self, key: &SectionKey, at: OffsetDateTime) -> Value {
        json!({"result":"OPEN","section":key.to_string(),"observation":self.last[key].evaluated(at)})
    }

    fn prepare(
        &mut self,
        q: &mut Query<'_, '_>,
        p: &mut Progress<'_>,
    ) -> Result<Option<Value>, CliError> {
        if self.events_only {
            return Ok(None);
        }
        p.check_cancelled()?;
        let service = q.service_status(p)?;
        p.check_cancelled()?;
        for key in &self.keys {
            if !service
                .term_window
                .visible_terms
                .iter()
                .any(|t| &t.term == key.term() && t.watchable)
            {
                return Err(CliError::cli(
                    CliErrorCode::NotWatchable,
                    format!("Term {} is outside the watchable window.", key.term()),
                )
                .with_detail(json!({"section":key})));
            }
        }
        let mut candidates = BTreeSet::new();
        for request in open::batch_requests(&self.keys) {
            p.check_cancelled()?;
            let result: OpenBatchStatusV1 = q.post(
                PRODUCT_OPEN_BATCH_STATUS_PATH,
                &request,
                request.batch.target().term(),
                p,
            )?;
            p.check_cancelled()?;
            for section in result.sections {
                let evidence = Observation {
                    state: section.state,
                    observed_at: section.freshness.observed_at,
                    fresh_until: section.freshness.fresh_until,
                    uncertainty: section.freshness.uncertainty,
                    observation_id: section.last_observation_id,
                    source: "STATUS_AT_START",
                };
                if section.freshness.state == OpenFreshnessState::Fresh
                    && evidence.state == OpenState::Open
                {
                    candidates.insert(section.section_key.clone());
                }
                self.last.insert(section.section_key, evidence);
            }
        }
        let missing: Vec<_> = self
            .keys
            .iter()
            .filter(|k| !self.last.contains_key(k))
            .collect();
        if !missing.is_empty() {
            return Err(CliError::cli(
                CliErrorCode::SectionsNotFound,
                "The baseline contains no status for one or more requested sections.",
            )
            .with_data(json!({"notFound":missing})));
        }
        let now = OffsetDateTime::now_utc();
        let max_age = self.call.args.duration("--max-age");
        for key in &self.keys {
            let evidence = &self.last[key];
            if candidates.contains(key)
                && evidence.fresh(now)
                && evidence
                    .observed_at
                    .is_some_and(|at| at <= now && (now - at) <= max_age)
            {
                q.evaluate_at(now);
                return Ok(Some(self.opened(key, now)));
            }
        }
        p.check_cancelled()?;
        let state = watch::read(q, p)?;
        p.check_cancelled()?;
        if self.call.args.flag("--no-add") {
            if let Some(missing) = self
                .keys
                .iter()
                .find(|k| watch::row(&state, k).is_none_or(|r| r.policy.is_none()))
            {
                return Err(CliError::cli(
                    CliErrorCode::NotInWatchList,
                    format!("Section {missing} has no desired watch."),
                ));
            }
        } else {
            let edit = Edit::Ensure {
                cleanup: self.call.args.flag("--remove-added"),
            };
            if self
                .keys
                .iter()
                .any(|key| edit.change(key, &state).is_some())
            {
                let remaining = self.observe_until.saturating_duration_since(Instant::now());
                self.observe_until -= (remaining / 10).min(Duration::from_millis(250));
                q.client.set_deadline(self.observe_until);
            }
            let commit = watch::change_tracked(q, p, &self.keys, edit, state, &mut self.pending)?;
            self.added = commit.changed;
            if self.call.args.flag("--remove-added") && !self.added.is_empty() {
                self.added_state = Some(commit.state);
            }
        }
        Ok(None)
    }

    fn verify(
        &mut self,
        state: DesiredWatchStateV1,
        checked_at: Instant,
        p: &mut Progress<'_>,
    ) -> Result<(), CliError> {
        self.account(checked_at);
        self.connection.stamps_valid_until = Some(checked_at + RECHECK);
        self.apply_state(&state, checked_at, p)?;
        self.connection.awaiting_frame = self
            .connection
            .last_server_frame_at
            .is_none()
            .then_some(state);
        Ok(())
    }

    fn receive_frame(
        &mut self,
        at: Instant,
        stopped_key: Option<&SectionKey>,
        p: &mut Progress<'_>,
    ) -> Result<(), CliError> {
        if self
            .connection
            .last_server_frame_at
            .is_some_and(|last| at.duration_since(last) >= SILENCE)
        {
            return Err(interrupted("CONNECTION_LOST"));
        }
        if let Some(key) = stopped_key {
            // Coverage requires every target. End the interval at receipt, before the HTTP recheck.
            self.account(at);
            if let Some(snapshot) = self.connection.awaiting_frame.as_mut()
                && let Some(entry) = snapshot
                    .entries
                    .iter_mut()
                    .find(|entry| &entry.section == key)
            {
                // Only this section's cached stamps lost their physical watch.
                entry.materialized = None;
            }
        }
        self.connection.last_server_frame_at = Some(at);
        if let Some(state) = self.connection.awaiting_frame.take()
            && self
                .connection
                .stamps_valid_until
                .is_some_and(|until| at < until)
        {
            // The first frame starts coverage now, without renewing the stamp deadline.
            self.apply_state(&state, at, p)?;
        }
        Ok(())
    }

    fn apply_state(
        &mut self,
        state: &DesiredWatchStateV1,
        at: Instant,
        p: &mut Progress<'_>,
    ) -> Result<(), CliError> {
        let fresh_frame = self
            .connection
            .last_server_frame_at
            .is_some_and(|last| at.duration_since(last) < SILENCE);
        let mut all = true;
        for key in &self.keys {
            let entry = watch::row(state, key)
                .filter(|e| e.policy.is_some())
                .ok_or_else(|| interrupted("WATCH_REMOVED"))?;
            let (s, why) = match watch::status(entry, state.authority_generation, 1) {
                ("RUNNING", _) if !fresh_frame => ("NOT_RUNNING", Some("NO_RECENT_SERVER_FRAME")),
                state => state,
            };
            if self.call.args.flag("--stream") {
                p.event(&json!({"type":"WATCH_STATE","section":key.to_string(),"state":s,"reason":why,"failure":entry.failure}),self.observe_until)?;
            }
            if s == "RUNNING" {
                self.ever_running.insert(key.clone());
            } else {
                all = false;
            }
            if entry
                .failure
                .is_some_and(|f| f.classification == DesiredWatchFailureClassV1::Permanent)
            {
                return Err(if self.ever_running.contains(key) {
                    interrupted("NOT_WATCHABLE")
                } else {
                    CliError::cli(
                        CliErrorCode::NotWatchable,
                        format!("Section {key} cannot be monitored."),
                    )
                }
                .with_detail(json!({"section":key,"failure":entry.failure})));
            }
        }
        self.connection.covered_since = all.then_some(at);
        Ok(())
    }

    fn connected(
        &mut self,
        mut socket: Socket,
        q: &mut Query<'_, '_>,
        p: &mut Progress<'_>,
    ) -> Result<Value, CliError> {
        self.connection = ConnectionEvidence::default();
        let mut listening = false;
        let mut recheck = Instant::now() + RECHECK;
        let mut stop = None;
        let mut first_check_pending = true;
        loop {
            let batch_started = Instant::now();
            let mut frames = 0;
            let mut idle = false;
            while batch_has_capacity(frames, batch_started.elapsed()) {
                p.check_cancelled()?;
                if Instant::now() >= self.observe_until {
                    return self.timeout(listening);
                }
                if socket.last_frame.elapsed() >= SILENCE {
                    return Err(interrupted("CONNECTION_LOST"));
                }
                let poll = socket.poll();
                if !listening {
                    // An upgrade alone does not establish that this invocation listened.
                    if Instant::now() >= self.observe_until {
                        return self.timeout(false);
                    }
                    listening = true;
                    self.connected_once = true;
                }
                let frame = poll?;
                if matches!(frame, Frame::Idle) {
                    idle = true;
                    break;
                }
                frames += 1;
                let event = match &frame {
                    Frame::Event(event) => Some(event.as_ref()),
                    _ => None,
                };
                let target_stop = match event {
                    Some(WatchServerEventV1::WatchStopped { stopped })
                        if !self.events_only && self.keys.contains(&stopped.section_key) =>
                    {
                        Some(stopped)
                    }
                    _ => None,
                };
                self.receive_frame(socket.last_frame, target_stop.map(|s| &s.section_key), p)?;
                let at = socket.received_at;
                let Some(event) = event else { continue };
                if (self.events_only || self.call.args.flag("--stream"))
                    && let Some(summary) = event_summary(event, &self.keys, at)
                {
                    self.events += 1;
                    p.event(&summary, self.observe_until)?;
                }
                if self.events_only {
                    continue;
                }
                if let Some(stopped) = target_stop
                    && stop.is_none()
                {
                    stop = Some(stopped.clone());
                    recheck = Instant::now();
                    break;
                }
                match event {
                    WatchServerEventV1::OpenObservation { fanout }
                        if self.keys.contains(fanout.observation.section_key()) =>
                    {
                        let key = fanout.observation.section_key().clone();
                        let evidence = Observation::live(&fanout.observation);
                        let open = evidence.state == OpenState::Open && evidence.fresh(at);
                        self.last.insert(key.clone(), evidence);
                        if open && stop.is_none() {
                            q.evaluate_at(at);
                            return Ok(self.opened(&key, at));
                        }
                    }
                    WatchServerEventV1::StartResult { result }
                        if stop.is_none()
                            && result
                                .items()
                                .iter()
                                .any(|item| self.keys.contains(item.section_key())) =>
                    {
                        recheck = Instant::now();
                    }
                    _ => {}
                }
            }
            if !self.events_only
                && ((first_check_pending && frames != 0) || Instant::now() >= recheck)
            {
                first_check_pending = false;
                q.client.set_deadline(
                    self.observe_until
                        .min(Instant::now() + Duration::from_millis(350)),
                );
                let read = watch::read(q, p);
                q.client.set_deadline(self.observe_until);
                match read {
                    Ok(state) => {
                        if let Some(stopped) = &stop {
                            if watch::row(&state, &stopped.section_key)
                                .is_none_or(|row| row.policy.is_none())
                            {
                                return Err(interrupted("WATCH_REMOVED"));
                            }
                            if matches!(
                                stopped.reason,
                                WatchStopReason::UnsupportedTarget
                                    | WatchStopReason::TermOutOfRange
                            ) {
                                return Err(interrupted("NOT_WATCHABLE"));
                            }
                            return Err(interrupted("CONNECTION_LOST"));
                        }
                        let checked_at = Instant::now();
                        self.verify(state, checked_at, p)?;
                        recheck = checked_at + RECHECK;
                    }
                    Err(e)
                        if matches!(
                            e.code_name(),
                            "INSTANCE_UNREACHABLE" | "STORAGE_BUSY" | "UPSTREAM_UNAVAILABLE"
                        ) =>
                    {
                        self.account(Instant::now());
                        self.connection.awaiting_frame = None;
                        self.connection.stamps_valid_until = None;
                        recheck = Instant::now() + Duration::from_secs(1);
                    }
                    Err(e) => return Err(e),
                }
                continue;
            }
            if idle {
                p.sleep(POLL.min(self.observe_until.saturating_duration_since(Instant::now())))?;
            }
        }
    }

    fn monitor(&mut self, q: &mut Query<'_, '_>, p: &mut Progress<'_>) -> Result<Value, CliError> {
        if let Some(result) = self.prepare(q, p)? {
            return Ok(result);
        }
        loop {
            let result = q
                .client
                .watch_socket(q.policy, self.observe_until, p)
                .and_then(|socket| self.connected(socket, q, p));
            self.account(Instant::now());
            match result {
                Ok(value) => return Ok(value),
                Err(e)
                    if e.code_name() == "WAIT_INTERRUPTED"
                        && e.interruption_reason()
                            .is_none_or(|s| s == "CONNECTION_LOST") => {}
                // A transport failure obtaining the session for a reconnect belongs
                // to the interrupted listener. Protocol and decoding errors pass through.
                Err(e) if self.connected_once && e.code_name() == "INSTANCE_UNREACHABLE" => {}
                Err(e) if e.code_name() == "INSTANCE_EXITED" => {
                    return Err(interrupted("INSTANCE_EXITED"));
                }
                Err(e) => return Err(e),
            }
            if Instant::now() >= self.observe_until {
                return self.timeout(false);
            }
            if self.events_only && !self.connected_once {
                return Err(CliError::cli(
                    CliErrorCode::InstanceUnreachable,
                    "The instance did not accept the watch WebSocket connection.",
                ));
            }
            q.client.rediscover(p).map_err(|e| {
                if e.code_name() == "INSTANCE_EXITED" {
                    interrupted("INSTANCE_EXITED")
                } else {
                    e
                }
            })?;
            if self.reconnects >= self.call.args.integer("--max-reconnects") {
                return Err(interrupted("CONNECTION_LOST"));
            }
            let delay = Duration::from_secs(match self.reconnects {
                0 => 1,
                1 => 2,
                _ => 5,
            });
            let resume = (Instant::now() + delay).min(self.observe_until);
            while Instant::now() < resume {
                p.check_cancelled()?;
                thread::sleep(POLL.min(resume.saturating_duration_since(Instant::now())));
            }
            if Instant::now() >= self.observe_until {
                return self.timeout(false);
            }
            self.reconnects += 1;
            if self.events_only || self.call.args.flag("--stream") {
                p.event(&json!({"type":"RECONNECT","attempt":self.reconnects,"delaySeconds":delay.as_secs()}),self.observe_until)?;
            }
        }
    }

    fn finish(&mut self, q: &mut Query<'_, '_>, p: &mut Progress<'_>) -> Result<Payload, CliError> {
        // Socket RAII closes the connection as the listener unwinds. This
        // scope still owns the original transaction receipts and revisions.
        let monitored =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.monitor(q, p)));
        let result = match monitored {
            Ok(result) => result,
            Err(panic) => {
                if self.call.args.flag("--remove-added")
                    && (self.pending.is_some() || !self.added.is_empty())
                {
                    let until = self
                        .call
                        .deadline()
                        .min(Instant::now() + PANIC_CLEANUP_LIMIT);
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.final_desired(q, p, until)
                    }));
                }
                std::panic::resume_unwind(panic);
            }
        };
        let result = match result {
            Err(e)
                if Instant::now() >= self.call.deadline()
                    && matches!(
                        e.code_name(),
                        "INSTANCE_UNREACHABLE" | "INSTANCE_START_TIMEOUT"
                    ) =>
            {
                self.timeout(false)
            }
            other => other,
        };
        self.account(Instant::now());
        let desired = (!self.events_only).then(|| self.final_desired(q, p, self.call.deadline()));
        let result = p.check_cancelled().and(result);
        let elapsed = self.call.started.elapsed();
        let mut data = match &result {
            Ok(v) => v.clone(),
            Err(e) => e.result_data().cloned().unwrap_or_else(|| json!({})),
        };
        data["waitedSeconds"] = json!(elapsed.as_secs_f64());
        if self.events_only {
            data["events"] = json!(self.events);
            data["reconnects"] = json!(self.reconnects);
        } else {
            data["coverage"] = json!({
                "runningSeconds": self.running.as_secs_f64(),
                "notRunningSeconds": elapsed.saturating_sub(self.running).as_secs_f64(),
                "reconnects": self.reconnects,
            });
            data["desiredWatch"] = desired.expect("wait monitors desired state");
        }
        match result {
            Ok(_) => Ok(Payload::plain(data)),
            Err(error) => {
                if let Some(reason) = error.interruption_reason() {
                    data["reason"] = json!(reason);
                }
                if error.code_name() == "WAIT_TIMEOUT" {
                    let now = q.evaluate();
                    let sections: Vec<_> = self.keys.iter().map(|key| {
                        let last = self.last.get(key);
                        json!({
                            "section": key.to_string(),
                            "lastObservation": last.map(|o|o.evaluated(now)),
                            "freshAtExit": last.is_some_and(|observation| observation.fresh(now)),
                        })
                    }).collect();
                    data["sections"] = json!(sections);
                }
                Err(error.with_data(data))
            }
        }
    }

    fn final_desired(
        &mut self,
        query: &mut Query<'_, '_>,
        progress: &mut Progress<'_>,
        until: Instant,
    ) -> Value {
        query.client.set_deadline(until);
        if let Some(pending) = self.pending.take() {
            // The receipt ledger can prove the revision allocated by these exact bytes.
            // Never retry a possibly uncommitted add after cancellation.
            let recovered = if progress.check_cancelled().is_ok() && Instant::now() < until {
                pending.send(query, progress).ok().and_then(Result::ok)
            } else {
                None
            };
            if let Some(commit) = recovered {
                self.added = commit.changed;
                if self.call.args.flag("--remove-added") {
                    self.added_state = Some(commit.state);
                }
            } else {
                let keys: Vec<_> = pending.keys().iter().map(ToString::to_string).collect();
                return json!({"added":[],"retained":[],"removed":[],"unverified":keys,"unverifiedCount":keys.len(),"cleanupError":"MUTATION_UNCONFIRMED"});
            }
        }
        let keys: Vec<_> = self.added.keys().cloned().collect();
        let mut result = json!({
            "added": keys.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "retained": [], "removed": [], "cleanupError": null,
        });
        if keys.is_empty() {
            return result;
        }

        let edit = Edit::RemoveUnchanged(&self.added);
        // Submit the original transaction's CAS directly. A conflicting writer
        // triggers a fresh read and excludes that writer's edits from cleanup.
        let snapshot = self
            .added_state
            .take()
            .filter(|state| keys.iter().any(|key| edit.change(key, state).is_some()));
        let final_state = if let Some(state) = snapshot {
            watch::change(query, progress, &keys, edit, state).map(|commit| {
                result["removed"] = json!(
                    commit
                        .changed
                        .keys()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                );

                commit.state
            })
        } else {
            watch::read(query, progress)
        };
        let unconfirmed: Vec<_> = self
            .added
            .iter()
            .filter(|(_, (_, revision))| *revision == 0)
            .map(|(k, _)| k.to_string())
            .collect();
        if !unconfirmed.is_empty() {
            result["unverified"] = json!(unconfirmed);
            result["cleanupError"] = json!("UNCONFIRMED_REVISION");
        }
        match final_state {
            Ok(state) => {
                let retained: Vec<_> = keys
                    .iter()
                    .filter(|key| watch::row(&state, key).is_some_and(|row| row.policy.is_some()))
                    .map(ToString::to_string)
                    .collect();
                result["retained"] = json!(retained);
            }
            Err(error) => {
                result["unverified"] = result["added"].clone();
                result["cleanupError"] = json!(error.code_name());
            }
        }
        if let Some(keys) = result["unverified"].as_array() {
            result["unverifiedCount"] = keys.len().into();
        }
        result
    }
}

fn event_summary(
    event: &WatchServerEventV1,
    keys: &[SectionKey],
    at: OffsetDateTime,
) -> Option<Value> {
    use WatchServerEventV1 as E;
    let include = |k: &SectionKey| keys.is_empty() || keys.contains(k);
    let (key, summary) = match event {
        E::StartResult { result } => {
            let items: Vec<_> = result
                .items()
                .iter()
                .filter(|i| include(i.section_key()))
                .collect();
            return (!items.is_empty()).then(||json!({"type":"START_RESULT","items":items,"activeWatchCount":result.active_watch_count()}));
        }
        E::OpenObservation { fanout } => {
            let o = &fanout.observation;
            let mut summary = Observation::live(o).evaluated(at);
            summary["type"] = json!("OPEN_OBSERVATION");
            summary["evaluatedAt"] = json!(
                at.format(&time::format_description::well_known::Rfc3339)
                    .unwrap()
            );
            summary["section"] = json!(o.section_key());
            summary["watchId"] = json!(fanout.active_watch_id);
            (Some(o.section_key()), summary)
        }
        E::WatchStopped { stopped } => (Some(&stopped.section_key), json!(event)),
        E::EpisodeUpdated { episode } => (
            Some(&episode.section_key),
            json!({"type":"EPISODE_UPDATED","section":episode.section_key,"episodeId":episode.episode_id,"watchId":episode.active_watch_id,"state":episode.state,"audibleCount":episode.audible_count}),
        ),
        E::AlertUpdated { alert } => (
            Some(&alert.episode.section_key),
            json!({"type":"ALERT_UPDATED","section":alert.episode.section_key,"watchId":alert.episode.active_watch_id,"episodeId":alert.episode.episode_id,"alertId":alert.alert_id,"visible":alert.visible}),
        ),
        E::CueOutcomeRecorded { receipt } => (Some(&receipt.section_key), json!(event)),
        E::AudioDisposition { audio } => {
            let section = match audio {
                WatchAudioDispositionV1::CueRequested { cue } => Some(&cue.section_key),
                WatchAudioDispositionV1::CueCancelled { section_key, .. }
                | WatchAudioDispositionV1::SilentMaxAudible { section_key, .. }
                | WatchAudioDispositionV1::CueQueued { section_key, .. } => Some(section_key),
                _ => None,
            };
            (section, json!(event))
        }
        E::Ping { .. } => (None, json!(event)),
    };
    key.map_or(keys.is_empty(), include).then_some(summary)
}

fn uuid(args: &ParsedArgs, name: &str) -> Option<TraceId> {
    match args.last(name) {
        Some(Arg::Uuid(id)) => Some(id),
        _ => None,
    }
}

fn control(
    call: &Invocation<'_>,
    keys: &[SectionKey],
    q: &mut Query<'_, '_>,
    p: &mut Progress<'_>,
) -> Result<Payload, CliError> {
    if !q
        .client
        .instance()
        .facts()
        .is_some_and(|facts| facts.watch_receipts)
    {
        return Err(CliError::cli(
            CliErrorCode::ReceiptsUnsupported,
            "The running instance does not advertise episode command receipts.",
        ));
    }
    let args = &call.args;
    // Observe the already active watch before connecting. Connecting the control
    // client itself could otherwise turn a dormant saved policy into an active one.
    let command = if args.flag("--all") {
        WatchClientCommandV1::AcknowledgeAllEpisodes {}
    } else {
        let key = &keys[0];
        let state = watch::read(q, p)?;
        let row = watch::row(&state, key)
            .filter(|r| watch::status(r, state.authority_generation, 1).0 == "RUNNING")
            .ok_or_else(|| {
                CliError::cli(
                    CliErrorCode::WatchNotActive,
                    format!("Section {key} has no active watch."),
                )
            })?;
        let watch_id = row.materialized.as_ref().unwrap().active_watch_id;
        if uuid(args, "--watch-id").is_some_and(|id| id != watch_id.trace_id()) {
            return Err(CliError::cli(
                CliErrorCode::WatchTargetNotFound,
                "The supplied watch ID does not match the active section.",
            ));
        }
        let mode = row.policy.as_ref().map(|policy| policy.notification_mode);
        if matches!(args.spec().id, CommandId::WatchAck | CommandId::WatchResume)
            && mode != Some(WatchNotificationMode::Continuous)
        {
            return Err(CliError::cli(
                CliErrorCode::EpisodeActionRejected,
                "This command requires a continuous watch.",
            ));
        }
        let episode = || WatchEpisodeTargetV1 {
            active_watch_id: watch_id,
            episode_id: uuid(args, "--episode").expect("required episode").into(),
            section_key: key.clone(),
        };
        match args.spec().id {
            CommandId::WatchAck => WatchClientCommandV1::AcknowledgeEpisode { episode: episode() },
            CommandId::WatchResume => {
                WatchClientCommandV1::ResumeTimedOutEpisode { episode: episode() }
            }
            CommandId::WatchResetAudible => WatchClientCommandV1::ResetAudibleCount {
                watch: ActiveWatchTargetV1 {
                    active_watch_id: watch_id,
                    section_key: key.clone(),
                },
            },
            CommandId::WatchDismiss => WatchClientCommandV1::DismissAlert {
                alert: WatchAlertTargetV1 {
                    active_watch_id: watch_id,
                    section_key: key.clone(),
                    episode_id: episode().episode_id,
                    alert_id: uuid(args, "--alert").expect("required alert").into(),
                },
            },
            _ => unreachable!(),
        }
    };
    let mut socket = q.client.watch_socket(q.policy, call.deadline(), p)?;
    let id = SystemTraceIdSource.next_trace_id();
    socket.command(id, ReceiptRequest::RequestCommandReceipt)?;
    loop {
        if Instant::now() >= call.deadline() {
            return Err(interrupted("CAPABILITY_UNCONFIRMED"));
        }
        match socket.poll()? {
            Frame::Ready(received) if received == id && Instant::now() < call.deadline() => break,
            Frame::Idle => thread::sleep(
                Duration::from_millis(5)
                    .min(call.deadline().saturating_duration_since(Instant::now())),
            ),
            _ => {}
        }
    }

    socket.command(id, &command)?;
    let barrier = SystemTraceIdSource.next_trace_id();
    socket.barrier(barrier)?;
    let mut receipt = None;
    let mut pong = false;
    while Instant::now() < call.deadline() {
        match socket.poll()? {
            Frame::Receipt(received, error, events) if received == id => {
                receipt = Some((error, events))
            }
            Frame::Pong(bytes) if bytes == barrier.to_string().as_bytes() => pong = true,
            Frame::Idle => thread::sleep(
                Duration::from_millis(5)
                    .min(call.deadline().saturating_duration_since(Instant::now())),
            ),
            _ => {}
        }
        if pong && let Some((error, events)) = receipt.take() {
            if let Some(code) = error {
                let code = if code == "WATCH_TARGET_NOT_FOUND" {
                    CliErrorCode::WatchTargetNotFound
                } else {
                    CliErrorCode::EpisodeActionRejected
                };
                return Err(CliError::cli(
                    code,
                    "The watch owner rejected this episode command.",
                ));
            }
            let at = socket.received_at;
            let events: Vec<_> = events
                .iter()
                .filter_map(|event| event_summary(event, &[], at))
                .collect();
            return Ok(Payload::array(
                json!({"accepted":true,"events":events}),
                "events",
            ));
        }
    }
    Err(interrupted("COMMAND_UNCONFIRMED"))
}

pub(super) fn run(call: &Invocation<'_>, p: &mut Progress<'_>) -> Response {
    respond(call, p, |q, p| {
        let id = call.args.spec().id;
        if id != CommandId::WatchEvents
            && !(id == CommandId::WatchWait && call.args.flag("--no-add"))
        {
            q.client.instance().require_verified()?;
        }
        let keys = watch::keys(&call.args, q, p)?;
        if matches!(
            call.args.spec().id,
            CommandId::WatchEvents | CommandId::WatchWait
        ) {
            Monitor::new(call, keys).finish(q, p)
        } else {
            control(call, &keys, q, p)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{CliPackage, args, output::ExitStatus};
    use crate::{DesiredWatchFailureReasonV1, DesiredWatchFailureV1, DesiredWatchMaterializedV1};
    #[test]
    fn a_busy_socket_yields_at_either_batch_boundary() {
        assert!(batch_has_capacity(31, Duration::from_millis(49)));
        assert!(!batch_has_capacity(32, Duration::ZERO));
        assert!(!batch_has_capacity(1, Duration::from_millis(50)));
        assert!(batch_has_capacity(0, Duration::from_millis(50)));
    }

    fn materialized_state(key: &SectionKey) -> DesiredWatchStateV1 {
        let policy = bcsp_contracts::WatchPolicyV1::default();
        DesiredWatchStateV1 {
            contract_version: 1,
            authority_generation: 1,
            entries: vec![crate::DesiredWatchEntryV1 {
                section: key.clone(),
                policy: Some(policy.clone()),
                revision: 1,
                materialization_epoch: 1,
                pending_disarm: false,
                blocked_on_slot: false,
                failure: None,
                materialized: Some(DesiredWatchMaterializedV1 {
                    authority_generation: 1,
                    revision: 1,
                    materialization_epoch: 1,
                    policy,
                    active_watch_id: SystemTraceIdSource.next_trace_id().into(),
                }),
            }],
        }
    }

    #[test]
    fn silent_stamps_at_fifteen_seconds_start_coverage_only_on_the_frame_at_twenty() {
        struct Events(Vec<Value>);
        impl crate::cli::EventOutput for Events {
            fn event(&mut self, event: &Value, _: Instant) -> Result<(), CliError> {
                self.0.push(event.clone());
                Ok(())
            }
        }
        let (spec, words) = args::resolve(
            ["watch", "wait", "92026/NB/10001", "--stream"]
                .map(str::to_owned)
                .to_vec(),
        )
        .unwrap();
        let package = CliPackage::from_executable("RBCSP.exe");
        let start = Instant::now();
        let call = Invocation {
            args: args::parse(spec, words).unwrap(),
            package: &package,
            started: start,
        };
        let at = |seconds| start + Duration::from_secs(seconds);
        let key = SectionKey::try_new("92026", "NB", "10001").unwrap();
        let mut monitor = Monitor::new(&call, vec![key.clone()]);
        let mut events = Events(Vec::new());
        let mut sink = Vec::new();
        let mut p = Progress {
            stdout: Some(&mut events),
            stderr: &mut sink,
            verbose: false,
            cancel: None,
        };

        monitor
            .verify(materialized_state(&key), at(15), &mut p)
            .unwrap();
        assert!(monitor.ever_running.is_empty());
        assert_eq!(monitor.connection.covered_since, None);
        monitor.receive_frame(at(20), None, &mut p).unwrap();
        assert!(monitor.ever_running.contains(&key));
        assert_eq!(monitor.connection.covered_since, Some(at(20)));
        // A later frame renews only the frame clock. The original stamps expire at 30 s.
        monitor.receive_frame(at(24), None, &mut p).unwrap();
        monitor.account(at(35));
        assert_eq!(monitor.running, Duration::from_secs(10));
        assert_eq!(events.0.len(), 2);
        assert_eq!(events.0[0]["state"], "NOT_RUNNING");
        assert_eq!(events.0[0]["reason"], "NO_RECENT_SERVER_FRAME");
        assert_eq!(events.0[1]["state"], "RUNNING");
    }

    #[test]
    fn stopping_one_target_ends_coverage_at_receipt_and_preserves_each_targets_history() {
        let (spec, words) = args::resolve(
            ["watch", "wait", "92026/NB/10001", "92026/NB/10002"]
                .map(str::to_owned)
                .to_vec(),
        )
        .unwrap();
        let package = CliPackage::from_executable("RBCSP.exe");
        let start = Instant::now();
        let call = Invocation {
            args: args::parse(spec, words).unwrap(),
            package: &package,
            started: start,
        };
        let stopped = SectionKey::try_new("92026", "NB", "10001").unwrap();
        let other = SectionKey::try_new("92026", "NB", "10002").unwrap();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut sink = Vec::new();
        let mut p = Progress {
            stdout: None,
            stderr: &mut sink,
            verbose: false,
            cancel: None,
        };

        for (targets, prior_frame, seconds, expected_failure) in [
            (vec![stopped.clone()], false, 0, ExitStatus::Rejected),
            (
                vec![stopped.clone(), other.clone()],
                false,
                0,
                ExitStatus::Rejected,
            ),
            (
                vec![stopped.clone(), other.clone()],
                true,
                3,
                ExitStatus::WaitInterrupted,
            ),
        ] {
            let mut state = materialized_state(&stopped);
            state.entries.extend(materialized_state(&other).entries);
            let watching_other = targets.contains(&other);
            let mut monitor = Monitor::new(&call, targets);
            monitor.verify(state.clone(), at(15), &mut p).unwrap();
            if prior_frame {
                monitor.receive_frame(at(17), None, &mut p).unwrap();
            }
            monitor
                .receive_frame(at(20), Some(&stopped), &mut p)
                .unwrap();
            assert_eq!(monitor.ever_running.contains(&stopped), prior_frame);
            assert_eq!(monitor.ever_running.contains(&other), watching_other);
            assert_eq!(monitor.connection.covered_since, None);
            // A later frame while the stop recheck is pending cannot revive the stopped target.
            monitor.receive_frame(at(21), None, &mut p).unwrap();
            state.entries[0].materialized = None;
            state.entries[0].failure = Some(DesiredWatchFailureV1 {
                classification: DesiredWatchFailureClassV1::Permanent,
                reason: DesiredWatchFailureReasonV1::UnsupportedTarget,
                retry_scheduled: false,
            });
            assert_eq!(
                monitor.verify(state, at(24), &mut p).unwrap_err().exit(),
                expected_failure
            );
            assert_eq!(monitor.running, Duration::from_secs(seconds));
        }
    }

    #[test]
    fn permanent_failure_before_and_after_confirmed_coverage_has_distinct_exit_status() {
        let (spec, args) = args::resolve(
            ["watch", "wait", "92026/NB/10001"]
                .map(str::to_owned)
                .to_vec(),
        )
        .unwrap();
        let package = CliPackage::from_executable("RBCSP.exe");
        let call = Invocation {
            args: args::parse(spec, args).unwrap(),
            package: &package,
            started: Instant::now(),
        };
        let key = SectionKey::try_new("92026", "NB", "10001").unwrap();
        let failure = Some(DesiredWatchFailureV1 {
            classification: DesiredWatchFailureClassV1::Permanent,
            reason: DesiredWatchFailureReasonV1::UnsupportedTarget,
            retry_scheduled: false,
        });
        let mut state = materialized_state(&key);
        let stamp = state.entries[0].materialized.take();
        state.entries[0].failure = failure;
        let mut monitor = Monitor::new(&call, vec![key]);
        let mut sink = Vec::new();
        let mut progress = Progress {
            stdout: None,
            cancel: None,
            stderr: &mut sink,
            verbose: false,
        };
        let before = monitor
            .verify(state.clone(), Instant::now(), &mut progress)
            .unwrap_err();
        assert_eq!(before.exit(), ExitStatus::Rejected);
        state.entries[0].failure = None;
        state.entries[0].materialized = stamp;
        monitor
            .receive_frame(Instant::now(), None, &mut progress)
            .unwrap();
        monitor
            .verify(state.clone(), Instant::now(), &mut progress)
            .unwrap();
        state.entries[0].failure = failure;
        state.entries[0].materialized = None;
        let after = monitor
            .verify(state.clone(), Instant::now(), &mut progress)
            .unwrap_err();
        assert_eq!(after.exit(), ExitStatus::WaitInterrupted);
        assert_eq!(after.interruption_reason(), Some("NOT_WATCHABLE"));
    }
}
