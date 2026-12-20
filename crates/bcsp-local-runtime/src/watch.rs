//! Local watch wiring: the admission source the shared watch manager
//! consults, and the local decorator that keeps the browser's watch socket
//! from being a second source of truth about what is monitored.
//!
//! The presence path is frozen here so the S2b pin -- an un-injected path
//! must 404 -- and the eventual registration cannot drift apart: the shared
//! host promises nothing about a path it was never given, and the 404 is the
//! local extension fallback's behaviour. The desired-watch path is NOT here:
//! it is an ordinary local HTTP resource (see `crate::desired`), and a page
//! that tries to open a socket on it reaches the HTTP handler.

use std::collections::BTreeMap;
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex};

use bcsp_application::{
    OpenRuntimeSnapshotRegistry, OutboundSender, SharedWatchSocket, WatchAdmissionSource,
    WebSocketExtension, is_product_campus,
};
use bcsp_contracts::{
    SectionKey, TermCampusKey, TraceId, WatchClientCommandV1, WsClientEnvelope,
    decode_versioned_envelope_json,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_local_user_state::PersonalStateStore;
use bcsp_open::{
    OpenProjectionError, project_current_open_observation, project_current_open_observations,
};
use bcsp_watch::{WatchManagerError, WatchStartAdmission};
use time::OffsetDateTime;

use crate::{
    DesiredWatchCoordinator, LocalConsole, LocalConsoleEvent, LocalPrimaryDatabase,
    LocalRuntimeCore, history::LocalWatchHistorySink, presence::LocalApiActivity,
};

/// Frozen path of the local presence route.
pub const LOCAL_PRESENCE_SOCKET_PATH: &str = "/api/v1/local/presence";

/// The local process opts into the complete count domain carried by the v1
/// watch wire. Public/default compositions intentionally retain their cap of
/// nine.
pub const LOCAL_MAX_ACTIVE_WATCHES: u8 = u8::MAX;
const _: () =
    assert!(bcsp_local_user_state::MAX_DESIRED_WATCHES == LOCAL_MAX_ACTIVE_WATCHES as usize);

struct LocalWatchAdmission {
    database: Arc<Mutex<LocalPrimaryDatabase>>,
    runtime: LocalRuntimeCore,
    open_runtime: Arc<OpenRuntimeSnapshotRegistry>,
}

impl WatchAdmissionSource for LocalWatchAdmission {
    fn admission_for(&self, section: &SectionKey) -> WatchStartAdmission {
        if !self.target_supported(section) {
            return WatchStartAdmission::UnsupportedTarget;
        }
        if !self.term_in_range(section) {
            return WatchStartAdmission::TermOutOfRange;
        }
        let target = section.target();
        let Ok(snapshot) = self.open_runtime.snapshot(&target) else {
            return WatchStartAdmission::TargetUnavailable;
        };
        let Ok(runtime) = self.runtime.projection_runtime(&snapshot) else {
            return WatchStartAdmission::TargetUnavailable;
        };
        let Ok(mut database) = self.database.lock() else {
            return WatchStartAdmission::TargetUnavailable;
        };
        admission_from_projection(project_current_open_observation(
            database.operational_mut(),
            section,
            &runtime,
        ))
    }

    fn admissions_for(&self, sections: &[SectionKey]) -> Vec<WatchStartAdmission> {
        let mut admissions = vec![WatchStartAdmission::TargetUnavailable; sections.len()];
        let mut targets = BTreeMap::<TermCampusKey, Vec<(usize, SectionKey)>>::new();
        for (position, section) in sections.iter().enumerate() {
            if !self.target_supported(section) {
                admissions[position] = WatchStartAdmission::UnsupportedTarget;
            } else if !self.term_in_range(section) {
                admissions[position] = WatchStartAdmission::TermOutOfRange;
            } else {
                targets
                    .entry(section.target())
                    .or_default()
                    .push((position, section.clone()));
            }
        }

        for (target, members) in targets {
            let projection = (|| {
                let snapshot = self.open_runtime.snapshot(&target).ok()?;
                let runtime = self.runtime.projection_runtime(&snapshot).ok()?;
                let mut database = self.database.lock().ok()?;
                let sections = members
                    .iter()
                    .map(|(_, section)| section.clone())
                    .collect::<Vec<_>>();
                project_current_open_observations(
                    database.operational_mut(),
                    &target,
                    &sections,
                    &runtime,
                )
                .ok()
            })();

            let Some(projection) = projection else {
                continue;
            };
            for (position, section) in members {
                admissions[position] = match projection.get(&section) {
                    Some(observation) => WatchStartAdmission::admitted(observation.clone()),
                    None => WatchStartAdmission::SectionNotFound,
                };
            }
        }
        admissions
    }

    fn target_supported(&self, section: &SectionKey) -> bool {
        is_product_campus(section.campus().as_str())
    }

    fn term_in_range(&self, section: &SectionKey) -> bool {
        watch_term_in_range(section, self.runtime.now())
    }
}

#[cfg(test)]
fn watch_target_supported(section: &SectionKey) -> bool {
    is_product_campus(section.campus().as_str())
}

fn watch_term_in_range(section: &SectionKey, now: OffsetDateTime) -> bool {
    RutgersTermWindow::at(now, RutgersTermWindowScope::Local).is_ok_and(|window| {
        window
            .visible_terms()
            .iter()
            .any(|term| term.watchable() && term.term() == section.term())
    })
}

fn admission_from_projection(
    projection: Result<Option<bcsp_contracts::OpenObservationV1>, OpenProjectionError>,
) -> WatchStartAdmission {
    match projection {
        Ok(observation) => WatchStartAdmission::admitted(observation),
        Err(OpenProjectionError::SectionNotPublished) => WatchStartAdmission::SectionNotFound,
        Err(_) => WatchStartAdmission::TargetUnavailable,
    }
}

pub fn create_local_watch_socket(
    database: Arc<Mutex<LocalPrimaryDatabase>>,
    history_store: PersonalStateStore,
    runtime: LocalRuntimeCore,
    open_runtime: Arc<OpenRuntimeSnapshotRegistry>,
) -> Result<Arc<SharedWatchSocket>, WatchManagerError> {
    create_local_watch_socket_with_history(database, history_store, runtime, open_runtime)
        .map(|(socket, _)| socket)
}

/// Like [`create_local_watch_socket`], also returning the history sink so
/// the runtime can ask its worker thread about the connection it owns.
pub(crate) fn create_local_watch_socket_with_history(
    database: Arc<Mutex<LocalPrimaryDatabase>>,
    history_store: PersonalStateStore,
    runtime: LocalRuntimeCore,
    open_runtime: Arc<OpenRuntimeSnapshotRegistry>,
) -> Result<(Arc<SharedWatchSocket>, Arc<LocalWatchHistorySink>), WatchManagerError> {
    let admission: Arc<dyn WatchAdmissionSource> = Arc::new(LocalWatchAdmission {
        database: database.clone(),
        runtime,
        open_runtime,
    });
    let history = Arc::new(LocalWatchHistorySink::new(history_store));
    let socket = Arc::new(SharedWatchSocket::try_new_with_max_active_watches(
        admission,
        history.clone(),
        NonZeroU8::new(LOCAL_MAX_ACTIVE_WATCHES).expect("the local watch limit is nonzero"),
    )?);
    Ok((socket, history))
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE", deny_unknown_fields)]
pub(crate) enum ReceiptRequest {
    RequestCommandReceipt,
}

struct ReceiptChannel {
    requested: Option<TraceId>,
    outbound: std::sync::Weak<OutboundSender>,
}

/// Connects transport audiences to the owner watches managed by the desired-watch
/// coordinator. Episode controls address that owner. Clients that request a
/// command receipt receive its decision after the corresponding outbound events.
pub struct LocalWatchRoute {
    receipts: Option<Mutex<BTreeMap<TraceId, ReceiptChannel>>>,
    enter_presence:
        Option<Box<dyn Fn() -> Option<crate::presence::WatchPresenceLease> + Send + Sync>>,
    leases: Mutex<BTreeMap<TraceId, crate::presence::WatchPresenceLease>>,
    watch: Arc<SharedWatchSocket>,
    coordinator: Arc<DesiredWatchCoordinator>,
    console: Option<Arc<LocalConsole>>,
    /// Where a connection opening or closing is recorded for the headless
    /// idle rule. The upgrade never passes through the route extension, and
    /// the rule otherwise counts connections only on its tick, so one that
    /// came and went between two ticks would not have been seen at all.
    api_activity: Option<Arc<LocalApiActivity>>,
}

impl LocalWatchRoute {
    pub const fn new(
        watch: Arc<SharedWatchSocket>,
        coordinator: Arc<DesiredWatchCoordinator>,
    ) -> Self {
        Self {
            receipts: None,
            enter_presence: None,
            leases: Mutex::new(BTreeMap::new()),
            watch,
            coordinator,
            console: None,
            api_activity: None,
        }
    }

    /// The loopback host invokes connect on its Tokio runtime. Keep command
    /// receipts private to the client that requested them.
    #[must_use]
    pub fn with_command_receipts(mut self) -> Self {
        self.receipts = Some(Mutex::new(BTreeMap::new()));
        self
    }

    pub(crate) fn with_presence(
        mut self,
        enter: impl Fn() -> Option<crate::presence::WatchPresenceLease> + Send + Sync + 'static,
    ) -> Self {
        self.enter_presence = Some(Box::new(enter));
        self
    }

    fn attach(&self, id: TraceId, outbound: OutboundSender, reports_audio: bool) -> bool {
        if reports_audio {
            return self.watch.connect_audience(id, outbound, true);
        }
        let Some(channels) = &self.receipts else {
            return self.watch.connect_audience(id, outbound, false);
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return self.watch.connect_audience(id, outbound, false);
        };
        let (sender, mut events) = OutboundSender::unbounded_pair();
        if !self.watch.connect_audience(id, sender, false) {
            return false;
        }
        let outbound = Arc::new(outbound);
        channels.lock().unwrap().insert(
            id,
            ReceiptChannel {
                requested: None,
                outbound: Arc::downgrade(&outbound),
            },
        );
        runtime.spawn(async move {
            while let Some(frame) = events.recv().await {
                if outbound.send(frame).is_err() {
                    break;
                }
            }
        });
        true
    }

    #[must_use]
    pub fn with_console(mut self, console: Arc<LocalConsole>) -> Self {
        self.console = Some(console);
        self
    }

    #[must_use]
    pub(crate) fn with_api_activity(mut self, api_activity: Arc<LocalApiActivity>) -> Self {
        self.api_activity = Some(api_activity);
        self
    }

    fn record_activity(&self) {
        if let Some(api_activity) = &self.api_activity {
            api_activity.record();
        }
    }

    fn report(&self, event: &LocalConsoleEvent) {
        if let Some(console) = &self.console {
            console.report(event);
        }
    }

    fn reconcile_audience(&self) {
        if let Err(error) = self.coordinator.audience_changed() {
            tracing::warn!(
                ?error,
                "desired-watch reconcile after an audience change failed"
            );
        }
    }
}

impl WebSocketExtension for LocalWatchRoute {
    fn connect(&self, connection_id: TraceId, outbound: OutboundSender) -> bool {
        self.connect_with_protocols(connection_id, outbound, "")
    }

    fn connect_with_protocols(
        &self,
        connection_id: TraceId,
        outbound: OutboundSender,
        offered: &str,
    ) -> bool {
        let reports_audio = offered
            .split(',')
            .any(|token| token.trim() == "bcsp.audio.v1");
        // Before the connection is attached: an idle check that runs between
        // the attach and this record would otherwise see neither.
        let lease = match &self.enter_presence {
            Some(enter) => match enter() {
                Some(lease) => Some(lease),
                None => return false,
            },
            None => None,
        };
        self.record_activity();
        if !self.attach(connection_id, outbound, reports_audio) {
            return false;
        }
        if let Some(lease) = lease {
            self.leases.lock().unwrap().insert(connection_id, lease);
        }
        // The first page to attach is what brings the stored intent back to
        // life, so this is the restore path after a restart as much as it is
        // the attach path.
        self.reconcile_audience();
        self.report(&LocalConsoleEvent::AlertsAttached);
        true
    }

    fn transport_activity(&self, connection_id: TraceId) {
        self.watch.transport_activity(connection_id);
    }

    fn receive_text(&self, connection_id: TraceId, message: &str) {
        let Ok(envelope) = decode_versioned_envelope_json::<WsClientEnvelope<WatchClientCommandV1>>(
            message.as_bytes(),
        ) else {
            if let Some(channels) = &self.receipts
                && let Ok(request) = decode_versioned_envelope_json::<
                    WsClientEnvelope<ReceiptRequest>,
                >(message.as_bytes())
                && let Some(channel) = channels.lock().unwrap().get_mut(&connection_id)
            {
                let id = request.message_id();
                channel.requested = Some(id);
                if let Some(out) = channel.outbound.upgrade() {
                    let ready = bcsp_contracts::WsServerEnvelope::new(
                        id,
                        serde_json::json!({"type":"RECEIPT_READY"}),
                    );
                    let _ = out.send(serde_json::to_string(&ready).expect("receipt ready"));
                }
                return;
            }
            // Let the shared socket log the rejection the one way it always
            // has; it will decode the same bytes and refuse them again.
            self.watch.receive_text(connection_id, message);
            return;
        };
        match envelope.payload() {
            WatchClientCommandV1::StartWatch { .. }
            | WatchClientCommandV1::StopWatch { .. }
            | WatchClientCommandV1::UpdatePolicy { .. } => {
                tracing::warn!(
                    "refused a legacy watch mutation on the local socket; desired-watch \
                     intent is submitted over HTTP",
                );
            }
            WatchClientCommandV1::AcknowledgeEpisode { .. }
            | WatchClientCommandV1::AcknowledgeAllEpisodes {}
            | WatchClientCommandV1::ResumeTimedOutEpisode { .. }
            | WatchClientCommandV1::ResetAudibleCount { .. }
            | WatchClientCommandV1::ReportCueOutcome { .. }
            | WatchClientCommandV1::DismissAlert { .. } => {
                let id = envelope.message_id();
                let result = self
                    .watch
                    .audience_owner_command(connection_id, envelope.into_payload());
                if let Err(error) = &result {
                    tracing::warn!(?error, "rejected a local episode command");
                }
                if let Some(channels) = &self.receipts
                    && let Some(channel) = channels.lock().unwrap().get_mut(&connection_id)
                    && channel.requested.take() == Some(id)
                {
                    let code = result.as_ref().err().map(|error| match error {
                        WatchManagerError::UnknownWatch
                        | WatchManagerError::UnknownEpisode
                        | WatchManagerError::UnknownAlert => "WATCH_TARGET_NOT_FOUND",
                        _ => "EPISODE_ACTION_REJECTED",
                    });
                    let payload = serde_json::json!({"type":"COMMAND_RECEIPT","error":code,"events":result.unwrap_or_default()});
                    let receipt = bcsp_contracts::WsServerEnvelope::new(id, payload);
                    if let Some(out) = channel.outbound.upgrade() {
                        let _ = out.send(serde_json::to_string(&receipt).expect("JSON receipt"));
                    }
                }
            }
            WatchClientCommandV1::HeartbeatAck { .. } => {
                self.watch.receive_text(connection_id, message);
            }
        }
    }

    fn disconnect(&self, connection_id: TraceId) {
        if let Some(channels) = &self.receipts {
            channels.lock().unwrap().remove(&connection_id);
        }
        self.watch.disconnect(connection_id);
        self.leases.lock().unwrap().remove(&connection_id);
        // After it is detached: the idle period starts when the connection
        // left, not at the last tick that happened to see it.
        self.record_activity();
        // The last page leaving tears the physical watches down and keeps
        // every row: closing a tab is not the user changing their mind.
        self.reconcile_audience();
        if self.watch.audience_connection_count() == 0 {
            self.report(&LocalConsoleEvent::AlertsDetached);
        }
    }

    fn tick(&self) {
        self.watch.tick();
        self.coordinator.tick();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcsp_contracts::SectionKey;

    #[test]
    fn admission_distinguishes_missing_section_and_missing_target() {
        assert_eq!(
            admission_from_projection(Ok(None)),
            WatchStartAdmission::admitted(None)
        );
        assert_eq!(
            admission_from_projection(Err(OpenProjectionError::SectionNotPublished)),
            WatchStartAdmission::SectionNotFound
        );
        assert_eq!(
            admission_from_projection(Err(OpenProjectionError::TargetNotPublished)),
            WatchStartAdmission::TargetUnavailable
        );
    }

    #[test]
    fn watch_admission_excludes_past_terms_and_terms_beyond_offset_two() {
        let now = time::macros::datetime!(2026-07-17 12:00 UTC);
        for (term, expected) in [
            ("92025", false),
            ("02026", false),
            ("12026", false),
            ("72026", true),
            ("92026", true),
            ("02027", true),
            ("12027", false),
        ] {
            let section = SectionKey::try_new(term, "NB", "12345").unwrap();
            assert_eq!(watch_term_in_range(&section, now), expected, "{term}");
        }
    }

    #[test]
    fn watch_targets_are_limited_to_the_three_product_campuses() {
        for campus in ["NB", "NK", "CM"] {
            let section = SectionKey::try_new("92026", campus, "12345").expect("section");
            assert!(watch_target_supported(&section), "{campus}");
        }
        for campus in ["NWK", "CAM", "ONLINE_NB"] {
            let section = SectionKey::try_new("92026", campus, "12345").expect("section");
            assert!(!watch_target_supported(&section), "{campus}");
        }
    }
}
