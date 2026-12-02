use super::*;
use bcsp_contracts::{WatchAlertDisposition, WatchAlertTargetV1};
use proptest::prelude::*;
use std::collections::VecDeque;

fn manager(connection: TraceId) -> WatchManager<FakeClock, FakeIds> {
    let mut manager = WatchManager::try_new(
        FakeClock::default(),
        FakeIds::default(),
        std::time::Duration::from_secs(3600),
    )
    .unwrap();
    manager.connect(connection).unwrap();
    manager
}

fn start_watch(
    manager: &mut WatchManager<FakeClock, FakeIds>,
    connection: TraceId,
    message: TraceId,
    key: &SectionKey,
    policy: &WatchPolicyV1,
) -> ActiveWatchTargetV1 {
    let result = manager
        .start(
            connection,
            message,
            start_items_with_policy([key.clone()], policy.clone()),
            &[],
        )
        .unwrap();
    ActiveWatchTargetV1 {
        active_watch_id: active_watch_id(start_result(&result.dispatch.events), key),
        section_key: key.clone(),
    }
}

fn observed_state() -> impl Strategy<Value = OpenState> {
    prop::sample::select(vec![OpenState::Open, OpenState::Closed, OpenState::Unknown])
}

#[derive(Clone, Copy, Debug)]
enum AlarmAction {
    Observe(OpenState),
    Ack,
    Dismiss,
    Resume,
    Tick(u64),
}

fn alarm_actions() -> impl Strategy<Value = Vec<AlarmAction>> {
    prop::collection::vec(
        prop_oneof![
            5 => observed_state().prop_map(AlarmAction::Observe),
            2 => Just(AlarmAction::Ack), 2 => Just(AlarmAction::Dismiss),
            2 => Just(AlarmAction::Resume), 3 => (0..15u64).prop_map(AlarmAction::Tick),
        ],
        1..80,
    )
}

proptest! {
    #[test]
    fn continuous_mixer_tracks_only_unacknowledged_open_episodes(actions in alarm_actions(), duration in 1..15u64) {
        let key = section(1);
        let connection = trace(1);
        let mut manager = manager(connection);
        let policy = WatchPolicyV1::new(
            WatchNotificationMode::Continuous,
            WatchMaxAudible::default(),
            WatchContinuousDurationV1::finite_seconds(duration).unwrap(),
        );
        let watch = start_watch(&mut manager, connection, trace(2), &key, &policy);
        let mut state = None;
        let mut episode_id = None;
        let mut alert_id = None;
        let mut dismissed = false;
        let mut elapsed = 0u64;
        let mut deadline = 0u64;
        let mut observations = 0;
        let mut seen_ids = std::collections::BTreeSet::new();
        let mut seen_alerts = std::collections::BTreeSet::new();
        for (step, action) in actions.into_iter().enumerate() {
            let was_active = state == Some(OpenEpisodeState::Unacknowledged);
            let target = episode_id.map(|id| WatchEpisodeTargetV1 {
                episode_id: id,
                active_watch_id: watch.active_watch_id,
                section_key: key.clone(),
            });
            let expected_alert = match action {
                AlarmAction::Observe(OpenState::Open)
                    if state.is_none() || state == Some(OpenEpisodeState::Closed) =>
                {
                    Some(WatchAlertDisposition::Opened)
                }
                AlarmAction::Observe(OpenState::Open) => Some(WatchAlertDisposition::Updated),
                AlarmAction::Observe(OpenState::Closed)
                    if state.is_some() && state != Some(OpenEpisodeState::Closed) =>
                {
                    Some(WatchAlertDisposition::Closed)
                }
                AlarmAction::Dismiss if state.is_some() => Some(WatchAlertDisposition::Dismissed),
                _ => None,
            };
            let mut opened = false;
            let events = match action {
                AlarmAction::Observe(value) => {
                    let seq = step as u64 + 1;
                    match value {
                        OpenState::Open => {
                            if state.is_none() || state == Some(OpenEpisodeState::Closed) {
                                state = Some(OpenEpisodeState::Unacknowledged);
                                deadline = elapsed + duration;
                                opened = true;
                                observations = 0;
                                dismissed = false;
                            }
                            observations += 1;
                        }
                        OpenState::Closed if state.is_some() => state = Some(OpenEpisodeState::Closed),
                        _ => {}
                    }
                    manager
                        .publish(observation(&key, seq, 1000 + seq, value))
                        .unwrap()
                        .dispatches
                        .remove(0)
                        .events
                }
                AlarmAction::Ack if target.is_some() => {
                    if was_active {
                        state = Some(OpenEpisodeState::Acknowledged);
                    }
                    manager
                        .acknowledge_episode(connection, target.unwrap())
                        .unwrap()
                        .events
                }
                AlarmAction::Resume if target.is_some() => {
                    let result = manager.resume_episode(connection, target.unwrap());
                    if state == Some(OpenEpisodeState::TimedOut) {
                        state = Some(OpenEpisodeState::Unacknowledged);
                        deadline = elapsed + duration;
                        result.unwrap().events
                    } else {
                        prop_assert!(result.is_err());
                        vec![]
                    }
                }
                AlarmAction::Dismiss if state.is_some() => {
                    dismissed = true;
                    let dispatch = manager
                        .dismiss_alert(
                            connection,
                            WatchAlertTargetV1 {
                                active_watch_id: watch.active_watch_id,
                                section_key: key.clone(),
                                episode_id: episode_id.unwrap(),
                                alert_id: alert_id.unwrap(),
                            },
                        )
                        .unwrap();
                    dispatch.events
                }
                AlarmAction::Tick(dt) => {
                    elapsed += dt;
                    manager
                        .clock_mut()
                        .advance(std::time::Duration::from_secs(dt));
                    if was_active && elapsed >= deadline {
                        state = Some(OpenEpisodeState::TimedOut);
                    }
                    manager
                        .tick()
                        .unwrap()
                        .dispatches
                        .into_iter()
                        .flat_map(|dispatch| dispatch.events)
                        .collect()
                }
                _ => vec![],
            };
            let current = latest_episode(&events);
            if opened {
                let id = current.expect("new episode").episode_id;
                prop_assert!(seen_ids.insert(id));
                episode_id = Some(id);
                alert_id = None;
            }
            if let Some(episode) = current {
                prop_assert_eq!(Some(episode.episode_id), episode_id);
                prop_assert_eq!(Some(episode.state), state);
                prop_assert_eq!(episode.observation_count.get(), observations);
                prop_assert_eq!(
                    episode.closed_at.is_some(),
                    state == Some(OpenEpisodeState::Closed)
                );
            }
            let alerts: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    WatchServerEventV1::AlertUpdated { alert } => Some(alert),
                    _ => None,
                })
                .collect();
            prop_assert_eq!(alerts.len(), usize::from(expected_alert.is_some()));
            if let Some(disposition) = expected_alert {
                let alert = alerts[0];
                prop_assert_eq!(alert.disposition, disposition);
                prop_assert_eq!(Some(alert.episode.episode_id), episode_id);
                prop_assert_eq!(alert.episode.active_watch_id, watch.active_watch_id);
                prop_assert_eq!(&alert.episode.section_key, &key);
                prop_assert_eq!(Some(alert.episode.state), state);
                prop_assert_eq!(
                    alert.visible,
                    !dismissed && state != Some(OpenEpisodeState::Closed)
                );
                if opened {
                    prop_assert!(seen_alerts.insert(alert.alert_id));
                    alert_id = Some(alert.alert_id);
                } else {
                    prop_assert_eq!(Some(alert.alert_id), alert_id);
                }
            }
            let active = state == Some(OpenEpisodeState::Unacknowledged);
            prop_assert_eq!(
                active_mixer(&events).cloned(),
                (active && !was_active)
                    .then(|| std::collections::BTreeSet::from([episode_id.unwrap()]))
            );
            let stopped = events.iter().any(|event| {
                matches!(
                    event,
                    WatchServerEventV1::AudioDisposition {
                        audio: WatchAudioDispositionV1::ContinuousMixerStopped { .. }
                    }
                )
            });
            prop_assert_eq!(stopped, was_active && !active);
            prop_assert_eq!(manager.active_watch_count(&key.target()), 1);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum CueAction {
    Observe(OpenState),
    Settle(WatchCueOutcome),
    Reset,
    ToggleWatch,
}

proptest! {
    #[test]
    fn one_shot_queue_conserves_observations_and_started_cues(
        cap in 1..=6u64,
        actions in prop::collection::vec(prop_oneof![
            6 => observed_state().prop_map(CueAction::Observe),
            3 => prop::sample::select(WatchCueOutcome::ALL.to_vec()).prop_map(CueAction::Settle),
            1 => Just(CueAction::Reset), 1 => Just(CueAction::ToggleWatch),
        ], 1..100),
    ) {
        let connection = trace(1);
        let key = section(1);
        let mut manager = manager(connection);
        let policy = WatchPolicyV1::new(
            WatchNotificationMode::OneShot,
            WatchMaxAudible::try_from(cap).unwrap(),
            WatchContinuousDurationV1::default(),
        );
        let mut watch = Some(start_watch(
            &mut manager,
            connection,
            trace(2),
            &key,
            &policy,
        ));
        let mut pending = VecDeque::new();
        let mut active_cue: Option<WatchAudioCueV1> = None;
        let mut audible_count = 0u64;
        for (step, action) in actions.into_iter().enumerate() {
            let seq = step as u64 + 1;
            let id = trace(1000 + seq);
            let mut queued = vec![];
            let mut silenced = vec![];
            let mut cancelled = vec![];
            let mut requested = None;
            let events = match action {
                CueAction::Observe(state) => {
                    if watch.is_some() && state == OpenState::Open {
                        if audible_count == cap {
                            silenced.push(id);
                        } else {
                            if pending.is_empty() {
                                requested = Some(id);
                            } else {
                                queued.push(id);
                            }
                            pending.push_back(id);
                        }
                    }
                    let dispatches = manager
                        .publish(observation(&key, seq, 1000 + seq, state))
                        .unwrap()
                        .dispatches;
                    prop_assert_eq!(dispatches.len(), usize::from(watch.is_some()));
                    dispatches.into_iter().flat_map(|d| d.events).collect()
                }
                CueAction::Settle(outcome) if active_cue.is_some() => {
                    let cue = active_cue.take().unwrap();
                    let WatchAudioTriggerV1::OneShotObservation { observation_id } = cue.trigger else {
                        panic!("expected a one-shot observation cue")
                    };
                    prop_assert_eq!(pending.pop_front(), Some(observation_id));
                    let report = manager
                        .report_cue_outcome(
                            connection,
                            WatchCueOutcomeReportV1 {
                                active_watch_id: cue.active_watch_id,
                                section_key: key.clone(),
                                cue_id: cue.cue_id,
                                outcome,
                                reported_at: BASE_WALL_TIME,
                            },
                        )
                        .unwrap();
                    let consumed = outcome == WatchCueOutcome::Started;
                    audible_count += u64::from(consumed);
                    prop_assert_eq!(cue_receipt(&report.events).audible_count_consumed, consumed);
                    prop_assert_eq!(cue_receipt(&report.events).audible_count, audible_count);
                    if audible_count == cap {
                        silenced.extend(pending.drain(..));
                    } else {
                        requested = pending.front().copied();
                    }
                    report.events
                }
                CueAction::Reset if watch.is_some() => {
                    audible_count = 0;
                    manager
                        .reset_audible_count(connection, watch.clone().unwrap())
                        .unwrap()
                        .events
                }
                CueAction::ToggleWatch => {
                    if let Some(watch) = watch.take() {
                        active_cue = None;
                        cancelled.extend(pending.drain(..));
                        manager.stop_watch(connection, watch).unwrap().events
                    } else {
                        audible_count = 0;
                        watch = Some(start_watch(
                            &mut manager,
                            connection,
                            trace(5000 + seq),
                            &key,
                            &policy,
                        ));
                        vec![]
                    }
                }
                _ => vec![],
            };
            let mut actual_queued = vec![];
            let mut actual_silent = vec![];
            let mut actual_cancelled = vec![];
            let mut requests = vec![];
            for event in &events {
                if let WatchServerEventV1::AudioDisposition { audio } = event {
                    match audio {
                        WatchAudioDispositionV1::CueQueued { observation_id, .. } => {
                            actual_queued.push(*observation_id)
                        }
                        WatchAudioDispositionV1::SilentMaxAudible { observation_id, .. } => {
                            actual_silent.push(*observation_id)
                        }
                        WatchAudioDispositionV1::CueCancelled { observation_id, .. } => {
                            actual_cancelled.push(*observation_id)
                        }
                        WatchAudioDispositionV1::CueRequested { cue } => {
                            let WatchAudioTriggerV1::OneShotObservation { observation_id } =
                                cue.trigger
                            else {
                                panic!("expected a one-shot observation cue")
                            };
                            requests.push(observation_id);
                            active_cue = Some(cue.clone());
                        }
                        _ => prop_assert!(false, "unexpected continuous audio event"),
                    }
                }
            }
            prop_assert_eq!(requests, requested.into_iter().collect::<Vec<_>>());
            prop_assert_eq!(actual_queued, queued);
            prop_assert_eq!(actual_silent, silenced);
            prop_assert_eq!(actual_cancelled, cancelled);
            prop_assert_eq!(active_cue.is_none(), pending.is_empty());
            prop_assert!(audible_count <= cap);
            if let Some(episode) = latest_episode(&events) {
                prop_assert_eq!(episode.audible_count, audible_count);
            }
            prop_assert_eq!(
                manager.active_watch_count(&key.target()),
                u64::from(watch.is_some())
            );
            prop_assert_eq!(
                manager.connection_watch_targets(connection),
                watch.clone().into_iter().collect::<Vec<_>>()
            );
        }
    }
}
