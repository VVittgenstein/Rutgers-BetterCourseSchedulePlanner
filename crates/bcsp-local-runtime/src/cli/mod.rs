//! The command line: `RBCSP.exe <command> [arguments] [options]`.
//!
//! RBCSP.exe with no arguments is the program a person starts; with any
//! argument it is this client. The client never opens the database and
//! never takes the package's single-instance lock: it asks the running
//! instance over its loopback HTTP routes, and starts a headless instance
//! when there is none. The one exception is `serve --headless`, which is
//! that instance.
//!
//! A command writes exactly one JSON document to stdout and nothing to
//! stderr unless `--verbose` is given; the exit code says what kind of next
//! step the result calls for. `help` succeeds with text and `serve` with the
//! console text of the instance it runs, and both still answer a usage
//! error with a document.

mod args;
mod commands;
mod discover;
#[cfg(test)]
mod golden;
mod http;
mod input;
mod launch;
mod output;
mod project;
mod spec;

use std::any::Any;
use std::ffi::OsString;
use std::fmt;
use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use self::args::ParsedArgs;
use self::commands::Outcome;
use self::output::{CliError, CliErrorCode, ExitStatus, Response, Style};
use crate::{LocalPathError, LocalRuntimeError, LocalRuntimePaths};

/// What `--timeout` defaults to for a command that does not take it.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(100);

/// The package a command acts on: the folder of the executable that runs it.
#[derive(Clone, Debug)]
pub struct CliPackage {
    /// The executable as the system reported it, before any canonical form:
    /// it is what a headless instance is started from, and a canonical
    /// Windows path carries a `\\?\` prefix some launchers do not take.
    executable: Result<PathBuf, String>,
}

impl CliPackage {
    /// The package of the running executable.
    pub fn current_executable() -> Self {
        Self {
            executable: std::env::current_exe().map_err(|error| error.to_string()),
        }
    }

    /// The package of `executable`; a test points this at a copy.
    pub fn from_executable(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: Ok(executable.into()),
        }
    }

    pub(crate) fn executable(&self) -> Result<&Path, CliError> {
        self.executable.as_deref().map_err(|error| {
            CliError::cli(
                CliErrorCode::Internal,
                format!("the location of RBCSP.exe is unknown: {error}"),
            )
        })
    }

    pub(crate) fn root(&self) -> Result<&Path, CliError> {
        self.executable()?.parent().ok_or_else(|| {
            CliError::cli(CliErrorCode::Internal, "the folder of RBCSP.exe is unknown")
        })
    }

    /// The package paths, as the runtime itself computes them.
    pub(crate) fn paths(&self) -> Result<LocalRuntimePaths, CliError> {
        self.runtime_paths().map_err(|error| {
            CliError::cli(
                CliErrorCode::Internal,
                format!("the package folder could not be resolved: {error}"),
            )
        })
    }

    fn runtime_paths(&self) -> Result<LocalRuntimePaths, LocalRuntimeError> {
        match &self.executable {
            Ok(executable) => Ok(LocalRuntimePaths::from_executable(executable)?),
            Err(error) => {
                Err(LocalPathError::CurrentExecutable(std::io::Error::other(error.clone())).into())
            }
        }
    }
}

/// A command line that named a command and passed its checks, with what it
/// acts on.
pub(crate) struct Invocation<'a> {
    pub(crate) args: ParsedArgs,
    pub(crate) package: &'a CliPackage,
    /// When the command started; every wait counts from here.
    pub(crate) started: Instant,
}

impl Invocation<'_> {
    /// When `--timeout` runs out.
    pub(crate) fn deadline(&self) -> Instant {
        let timeout = if self.args.accepts("--timeout") {
            self.args.duration("--timeout")
        } else {
            DEFAULT_TIMEOUT
        };
        self.started + timeout
    }
}

/// Progress notes for `--verbose`, and the one stderr report `serve` makes
/// when it cannot start.
pub(crate) struct Progress<'a> {
    stderr: &'a mut dyn Write,
    verbose: bool,
}

impl Progress<'_> {
    /// A progress note, written only with `--verbose`. Never a session
    /// nonce: nothing that holds one is ever formatted into a note.
    pub(crate) fn note(&mut self, note: fmt::Arguments<'_>) {
        if self.verbose {
            let _ = writeln!(self.stderr, "rbcsp: {note}");
            let _ = self.stderr.flush();
        }
    }

    pub(crate) fn report(&mut self, text: &str) {
        let _ = writeln!(self.stderr, "{text}");
        let _ = self.stderr.flush();
    }
}

/// Runs the command line `arguments` -- the process arguments after the
/// executable -- for the package of the running executable, on the process's
/// stdout and stderr.
pub fn run_cli(arguments: Vec<OsString>) -> ExitCode {
    let serving = arguments.first().is_some_and(|first| first == "serve");
    if !serving {
        // A panic becomes an INTERNAL document on stdout. The default hook
        // would also print it to stderr, which stays empty unless
        // --verbose. `serve` keeps the default: it is the runtime, and its
        // console is where a person looks.
        panic::set_hook(Box::new(|_| {}));
    }
    let package = CliPackage::current_executable();
    // Not locked for the duration: `serve` runs the console's writer
    // thread, which prints through its own handle.
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    ExitCode::from(run_cli_with(arguments, &package, &mut stdout, &mut stderr))
}

/// [`run_cli`] with the package and both output streams given, for a test.
/// Returns the exit code.
pub fn run_cli_with(
    arguments: Vec<OsString>,
    package: &CliPackage,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let mut writing = false;
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        execute(arguments, package, &mut *stdout, &mut *stderr, &mut writing)
    }));
    match result {
        Ok(code) => code,
        Err(payload) => {
            if !writing {
                let error = CliError::cli(
                    CliErrorCode::Internal,
                    format!(
                        "the command line failed: {}",
                        panic_message(payload.as_ref())
                    ),
                );
                let written =
                    output::finish(Response::failure(error), None, Style::default(), None);
                let _ = stdout
                    .write_all(&written.bytes)
                    .and_then(|()| stdout.flush());
            }
            ExitStatus::Internal.code()
        }
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic without a message".to_owned())
}

fn execute(
    arguments: Vec<OsString>,
    package: &CliPackage,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    writing: &mut bool,
) -> u8 {
    let started = Instant::now();
    let words = match args::text_arguments(arguments) {
        Ok(words) => words,
        Err(error) => {
            return emit(
                stdout,
                writing,
                Response::failure(error),
                None,
                Style::default(),
                None,
            );
        }
    };
    // Until the command line is parsed, the output options are taken at
    // their word, so a usage error is written the way the caller asked.
    let asked = Style {
        pretty: words.iter().any(|word| word == "--pretty"),
        utf8: words.iter().any(|word| word == "--utf8"),
    };
    let (spec, rest) = match args::resolve(words) {
        Ok(resolved) => resolved,
        Err(error) => return emit(stdout, writing, Response::failure(error), None, asked, None),
    };
    let path = spec.path();
    let parsed = match args::parse(spec, rest) {
        Ok(parsed) => parsed,
        Err(error) => {
            return emit(
                stdout,
                writing,
                Response::failure(error),
                Some(&path),
                asked,
                None,
            );
        }
    };
    let style = Style {
        pretty: parsed.flag("--pretty"),
        utf8: parsed.flag("--utf8"),
    };
    let max_bytes = parsed
        .accepts("--max-bytes")
        .then(|| parsed.integer("--max-bytes"));
    let mut progress = Progress {
        stderr,
        verbose: parsed.flag("--verbose"),
    };
    let invocation = Invocation {
        args: parsed,
        package,
        started,
    };
    match commands::run(&invocation, &mut progress) {
        Outcome::Text(text) => write_once(stdout, writing, text.as_bytes(), ExitStatus::Success),
        Outcome::Exit(exit) => exit.code(),
        Outcome::Document(response) => {
            emit(stdout, writing, response, Some(&path), style, max_bytes)
        }
    }
}

fn emit(
    stdout: &mut dyn Write,
    writing: &mut bool,
    response: Response,
    command: Option<&str>,
    style: Style,
    max_bytes: Option<u64>,
) -> u8 {
    let written = output::finish(response, command, style, max_bytes);
    write_once(stdout, writing, &written.bytes, written.exit)
}

/// The one write of the command. A caller that closed its end of the pipe
/// gets exit 1, not a panic.
fn write_once(stdout: &mut dyn Write, writing: &mut bool, bytes: &[u8], exit: ExitStatus) -> u8 {
    *writing = true;
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Ok(()) => exit.code(),
        Err(_) => ExitStatus::Internal.code(),
    }
}
