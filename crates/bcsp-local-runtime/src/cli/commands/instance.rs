//! `instance status`, `instance start` and `instance stop`.

use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::LocalHeadlessIdleExit;
use crate::cli::discover::{
    Discovery, InstanceReport, LiveInstance, LockRecordState, POLL_INTERVAL, Reach, StartPlan,
};
use crate::cli::http::{InstanceClient, Request, RetryPolicy};
use crate::cli::output::{CliError, CliErrorCode, ErrorCode, Payload, Response};
use crate::cli::{Invocation, Progress};

/// The route every page's exit control posts to.
const LOCAL_EXIT_PATH: &str = "/api/v1/local/exit";

/// `data` when no instance is running.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NotRunningReport {
    running: bool,
    lock_record: LockRecordState,
}

/// `data` of `instance start`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StartReport {
    #[serde(flatten)]
    instance: InstanceReport,
    /// Whether this call launched `serve --headless`. With several calls at
    /// once, the instance found can be one another call launched.
    launched_by_this_call: bool,
    /// From the start of the command until the instance answered.
    waited_milliseconds: u64,
}

/// `data` of `instance stop` once the instance has gone.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StoppedReport {
    stopped: bool,
    waited_milliseconds: u64,
}

/// `data` of `instance stop` when nothing was running.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NotStoppedReport {
    stopped: bool,
    reason: &'static str,
    lock_record: LockRecordState,
}

fn milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// A response about `instance`, with its `meta.instance` and warnings.
fn about(instance: &LiveInstance, launched: bool, result: Result<Payload, CliError>) -> Response {
    let mut response = match result {
        Ok(payload) => Response::success(payload),
        Err(error) => Response::failure(error),
    };
    response.instance = Some(instance.meta(launched));
    response.warnings = instance.warnings();
    response
}

pub(super) fn status(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let reach = match Reach::new(invocation.package, invocation.deadline(), None) {
        Ok(reach) => reach,
        Err(error) => return Response::failure(error),
    };
    progress.note(format_args!("reading the instance record"));
    match reach.discover() {
        Err(error) => Response::failure(error),
        Ok(Discovery::NotRunning(state)) => Response::success(Payload::plain(NotRunningReport {
            running: false,
            lock_record: state,
        })),
        Ok(Discovery::Live(instance)) => {
            about(&instance, false, Ok(Payload::plain(instance.report())))
        }
    }
}

pub(super) fn start(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let args = &invocation.args;
    let idle_exit = match LocalHeadlessIdleExit::new(args.duration("--idle-exit")) {
        Ok(idle_exit) => idle_exit,
        Err(error) => {
            return Response::failure(CliError::cli(
                CliErrorCode::UsageError,
                format!("--idle-exit is not accepted: {error}"),
            ));
        }
    };
    let plan = StartPlan {
        timeout: args.duration("--start-timeout"),
        idle_exit,
    };
    let mut reach = match Reach::new(invocation.package, invocation.deadline(), Some(plan)) {
        Ok(reach) => reach,
        Err(error) => return Response::failure(error),
    };
    match reach.running_instance(progress) {
        Err(error) => Response::failure(error),
        Ok(instance) => {
            if let Err(error) = instance.require_verified() {
                return about(&instance, false, Err(error));
            }
            let launched = reach.launched();
            let report = StartReport {
                instance: instance.report(),
                launched_by_this_call: launched,
                waited_milliseconds: milliseconds(invocation.started.elapsed()),
            };
            about(&instance, launched, Ok(Payload::plain(report)))
        }
    }
}

/// What discovery finds, waiting through an empty record until `until`: a
/// record with nothing in it is an instance that has taken the package and
/// is still starting, and it is stopped once it has written its address.
/// A record still empty at `until` is INSTANCE_STOP_TIMEOUT: the instance
/// may still be starting, or one ended before it wrote its address.
fn discover_past_an_empty_record(
    reach: &Reach<'_>,
    until: Instant,
    progress: &mut Progress<'_>,
) -> Result<Discovery, CliError> {
    let began = Instant::now();
    let mut noted = false;
    loop {
        match reach.discover()? {
            Discovery::NotRunning(LockRecordState::Empty) => {
                let now = Instant::now();
                if now >= until {
                    return Err(CliError::cli(
                        CliErrorCode::InstanceStopTimeout,
                        format!(
                            "the instance record stayed empty for {} ms: an instance is still \
                             starting, or one ended before it wrote its address",
                            milliseconds(now.duration_since(began))
                        ),
                    )
                    .with_detail(reach.lock_record_detail(LockRecordState::Empty))
                    .with_retry_after(5));
                }
                if !noted {
                    noted = true;
                    progress.note(format_args!(
                        "the instance record is empty, so an instance is starting; waiting for \
                         its address"
                    ));
                }
                thread::sleep(POLL_INTERVAL.min(until - now));
            }
            found => return Ok(found),
        }
    }
}

pub(super) fn stop(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let args = &invocation.args;
    let force = args.flag("--force");
    let deadline = invocation.deadline();
    let wait_until = (Instant::now() + args.duration("--wait")).min(deadline);
    let mut reach = match Reach::new(invocation.package, deadline, None) {
        Ok(reach) => reach,
        Err(error) => return Response::failure(error),
    };
    let instance = match discover_past_an_empty_record(&reach, wait_until, progress) {
        Err(error) => return Response::failure(error),
        Ok(Discovery::NotRunning(state)) => {
            return Response::success(Payload::plain(NotStoppedReport {
                stopped: false,
                reason: "NOT_RUNNING",
                lock_record: state,
            }));
        }
        Ok(Discovery::Live(instance)) => instance,
    };
    if let Err(error) = instance.require_verified() {
        return about(&instance, false, Err(error));
    }
    let instance = if instance.running() {
        if !force {
            let refusal = match instance.facts() {
                Some(facts) if facts.pages > 0 => Some(
                    CliError::cli(
                        CliErrorCode::InstanceInUse,
                        format!("{} page(s) are open on the instance", facts.pages),
                    )
                    .with_data(serde_json::json!({ "pages": facts.pages })),
                ),
                Some(_) => None,
                None => Some(
                    CliError::cli(
                        CliErrorCode::InstanceInUse,
                        "the instance does not report its pages, so a page may be open",
                    )
                    .with_data(serde_json::json!({ "pages": null })),
                ),
            };
            if let Some(refusal) = refusal {
                return about(&instance, false, Err(refusal));
            }
        }
        progress.note(format_args!(
            "asking the instance at {} to exit",
            instance.origin()
        ));
        let mut client = InstanceClient::new(&mut reach, instance.clone());
        let sent = client.send(
            &Request::post(LOCAL_EXIT_PATH, Vec::new()),
            RetryPolicy {
                wait_ready: Duration::ZERO,
                // A second exit request asks for nothing the first did not.
                resend_after_transport_failure: true,
                // Only to the instance whose pages were checked: another
                // that took the package meanwhile was not asked about its
                // pages, and is not this command's to stop.
                same_instance_only: true,
            },
            progress,
        );
        match sent {
            Ok(_) => client.into_instance(),
            // Gone, or on its way out, while it was being asked: what the
            // caller wanted. Its record is waited for like any other exit.
            Err(error) if error.code() == ErrorCode::Cli(CliErrorCode::InstanceExited) => instance,
            Err(error) => return about(&instance, false, Err(error)),
        }
    } else {
        progress.note(format_args!(
            "the instance at {} is already exiting",
            instance.origin()
        ));
        instance
    };
    progress.note(format_args!(
        "waiting for the instance to remove its record"
    ));
    let result = if reach.wait_until_released(instance.url(), wait_until) {
        Ok(Payload::plain(StoppedReport {
            stopped: true,
            waited_milliseconds: milliseconds(invocation.started.elapsed()),
        }))
    } else {
        Err(CliError::cli(
            CliErrorCode::InstanceStopTimeout,
            format!(
                "the instance at {} still holds its record after {} ms",
                instance.origin(),
                milliseconds(invocation.started.elapsed())
            ),
        )
        .with_retry_after(5))
    };
    about(&instance, false, result)
}
