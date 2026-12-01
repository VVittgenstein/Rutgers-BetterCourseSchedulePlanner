//! `serve --headless`: the headless instance itself, in this process.

use super::Outcome;
use crate::cli::output::{CliError, CliErrorCode, ExitStatus, Response};
use crate::cli::{Invocation, Progress};
use crate::{LocalHeadlessIdleExit, StartupFailureReport};

pub(super) fn run(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Outcome {
    let idle_exit = match LocalHeadlessIdleExit::new(invocation.args.duration("--idle-exit")) {
        Ok(idle_exit) => idle_exit,
        Err(error) => {
            return Outcome::Document(Response::failure(CliError::cli(
                CliErrorCode::UsageError,
                format!("--idle-exit is not accepted: {error}"),
            )));
        }
    };
    // From here on the console is the runtime's, exactly as when RBCSP.exe
    // runs with no arguments; a failure to start is reported the same way.
    let result = invocation
        .package
        .runtime_paths()
        .and_then(|paths| crate::lifecycle::run_headless_for(paths, idle_exit));
    match result {
        Ok(()) => Outcome::Exit(ExitStatus::Success),
        Err(error) => {
            progress.report(&StartupFailureReport::from_error(&error).to_string());
            Outcome::Exit(ExitStatus::Internal)
        }
    }
}
