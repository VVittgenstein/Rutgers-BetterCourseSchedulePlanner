//! Windows-local composition root.

#![forbid(unsafe_code)]
#![deny(warnings)]

fn main() -> std::process::ExitCode {
    // Any argument makes this run the command line, decided before the
    // single-instance lock is taken: a command-line call never becomes the
    // program a person started, and never opens a browser.
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if !arguments.is_empty() {
        return bcsp_local_runtime::run_cli(arguments);
    }
    match bcsp_local_runtime::run_blocking() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "{}",
                bcsp_local_runtime::StartupFailureReport::from_error(&error)
            );
            std::process::ExitCode::FAILURE
        }
    }
}
