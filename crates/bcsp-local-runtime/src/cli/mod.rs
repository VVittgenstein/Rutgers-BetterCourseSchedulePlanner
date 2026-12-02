//! The command line: `RBCSP.exe <command> [arguments] [options]`.
//!
//! RBCSP.exe with no arguments is the program a person starts; with any
//! argument it is this client. The client never opens the database and
//! never takes the package's single-instance lock: it asks the running
//! instance over its loopback HTTP routes, and starts a headless instance
//! when there is none. The one exception is `serve --headless`, which is
//! that instance.
//!
//! JSON commands write a final result envelope. Event streams also write progress
//! as JSON Lines. Help and the foreground service write text.

#[cfg(unix)]
pub(crate) fn foreign_package(
    url: &crate::LoopbackBrowserUrl,
    paths: &LocalRuntimePaths,
    deadline: Instant,
) -> bool {
    matches!(
        discover::ask(url.clone(), &paths.package_id(), deadline),
        Ok(discover::Discovery::NotRunning(
            discover::LockRecordState::ForeignPackage
        ))
    )
}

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
mod ws;

use std::any::Any;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use self::args::ParsedArgs;
use self::commands::Outcome;
use self::output::{CliError, CliErrorCode, ExitStatus, Response, Style};
use crate::{LocalPathError, LocalRuntimeError, LocalRuntimePaths};

static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn interrupted() -> bool {
    INTERRUPTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// What `--timeout` defaults to for a command that does not take it.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(100);
const OUTPUT_FINISH_GRACE: Duration = Duration::from_millis(200);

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
    stdout: Option<&'a mut dyn EventOutput>,
    verbose: bool,
    cancel: Option<&'a dyn Fn() -> bool>,
}

impl Progress<'_> {
    fn check_cancelled(&self) -> Result<(), CliError> {
        if self.cancel.is_some_and(|check| check()) {
            Err(
                CliError::cli(CliErrorCode::WaitInterrupted, "Watch interrupted.")
                    .with_detail(serde_json::json!({"kind":"INTERRUPTION","reason":"INTERRUPTED"})),
            )
        } else {
            Ok(())
        }
    }
    fn sleep(&self, duration: Duration) -> Result<(), CliError> {
        let until = Instant::now() + duration;
        loop {
            self.check_cancelled()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(if self.cancel.is_some() {
                left.min(Duration::from_millis(50))
            } else {
                left
            });
        }
    }

    /// A progress note, written only with `--verbose`. Never a session
    /// nonce: nothing that holds one is ever formatted into a note.
    pub(crate) fn note(&mut self, note: fmt::Arguments<'_>) {
        if self.verbose {
            let _ = self.stderr.write_all(format!("rbcsp: {note}\n").as_bytes());
            let _ = self.stderr.flush();
        }
    }

    pub(crate) fn event(
        &mut self,
        event: &serde_json::Value,
        until: Instant,
    ) -> Result<(), CliError> {
        self.stdout
            .as_deref_mut()
            .expect("event stream")
            .event(event, until)
    }

    pub(crate) fn report(&mut self, text: &str) {
        let _ = self.stderr.write_all(format!("{text}\n").as_bytes());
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
    let _signals = if arguments.first().is_some_and(|word| word == "watch")
        && arguments
            .get(1)
            .is_some_and(|word| word == "wait" || word == "events")
    {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .ok()
            .inspect(|runtime| {
                runtime.spawn(async {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        INTERRUPTED.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            })
    } else {
        None
    };
    let package = CliPackage::current_executable();
    let Ok(stdout) = ProcessOutput::spawn() else {
        return ExitCode::from(ExitStatus::Internal.code());
    };
    let mut stderr = ProcessStderr::default();
    let code = guarded_target(LineTarget::Process(stdout), |out| {
        let exit = execute(arguments, &package, out, &mut stderr, &interrupted);
        stderr.finish(out.deadline);
        exit
    });
    ExitCode::from(code)
}

/// [`run_cli`] with the package and both output streams given, for a test.
/// Returns the exit code.
pub fn run_cli_with(
    arguments: Vec<OsString>,
    package: &CliPackage,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    run_cli_with_cancellation(arguments, package, stdout, stderr, &interrupted)
}

/// Runs a CLI invocation with a caller-supplied watch cancellation signal.
pub fn run_cli_with_cancellation(
    arguments: Vec<OsString>,
    package: &CliPackage,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    cancel: &dyn Fn() -> bool,
) -> u8 {
    guarded_output(stdout, |out| {
        execute(arguments, package, out, stderr, cancel)
    })
}

/// Only the process entry uses this worker. The producer waits for each
/// complete line's flush receipt, so there is at most one outstanding write.
struct ProcessOutput {
    lines: mpsc::SyncSender<Vec<u8>>,
    receipts: mpsc::Receiver<(Instant, io::Result<()>)>,
}

impl ProcessOutput {
    fn spawn() -> io::Result<Self> {
        let (lines, requests) = mpsc::sync_channel::<Vec<u8>>(1);
        let (done, receipts) = mpsc::sync_channel(1);
        // Dropping the sender ends an idle worker. A worker blocked in an OS
        // pipe write is detached and ends with the process.
        std::thread::Builder::new()
            .name("rbcsp-cli-stdout".into())
            .spawn(move || {
                let mut output = match process_stream(io::stdout()) {
                    Ok(output) => output,
                    Err(error) => {
                        let _ = done.send((Instant::now(), Err(error)));
                        return;
                    }
                };
                for line in requests {
                    let result = output.write_all(&line).and_then(|()| output.flush());
                    let failed = result.is_err();
                    if done.send((Instant::now(), result)).is_err() || failed {
                        break;
                    }
                }
            })?;
        Ok(Self { lines, receipts })
    }

    fn write_line(&self, bytes: Vec<u8>, until: Instant) -> io::Result<()> {
        if Instant::now() >= until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.lines
            .try_send(bytes)
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        let (finished, result) = self
            .receipts
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
                mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
            })?;
        if finished > until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        result
    }
}

/// Progress notes have no delivery guarantee. Queue complete notes without
/// waiting, keeping their OS writes independent of the result stream.
#[derive(Default)]
struct ProcessStderr {
    worker: Option<StderrWorker>,
}

struct StderrWorker {
    lines: mpsc::SyncSender<Vec<u8>>,
    finished: mpsc::Receiver<()>,
}

impl StderrWorker {
    fn spawn() -> io::Result<Self> {
        let (lines, requests) = mpsc::sync_channel::<Vec<u8>>(4);
        let (done, finished) = mpsc::channel();
        std::thread::Builder::new()
            .name("rbcsp-cli-stderr".into())
            .spawn(move || {
                if let Ok(mut stderr) = process_stream(io::stderr()) {
                    for line in requests {
                        if stderr
                            .write_all(&line)
                            .and_then(|()| stderr.flush())
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                let _ = done.send(());
            })?;
        Ok(Self { lines, finished })
    }
}

impl Write for ProcessStderr {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let worker = match &self.worker {
            Some(worker) => worker,
            None => self.worker.insert(StderrWorker::spawn()?),
        };
        let _ = worker.lines.try_send(bytes.to_vec());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ProcessStderr {
    fn finish(self, until: Instant) {
        if let Some(worker) = self.worker {
            drop(worker.lines);
            // Give an ordinary pipe time to flush the last note. A blocked
            // diagnostics stream cannot extend the command's output deadline.
            let left = until.saturating_duration_since(Instant::now());
            let _ = worker
                .finished
                .recv_timeout(left.min(Duration::from_millis(20)));
        }
    }
}

#[cfg(unix)]
use std::os::fd::AsFd as NativeStream;
#[cfg(windows)]
use std::os::windows::io::AsHandle as NativeStream;

#[cfg(any(unix, windows))]
fn process_stream(
    stream: impl Write + IsTerminal + NativeStream + 'static,
) -> io::Result<Box<dyn Write>> {
    // Leave the standard library's console locks free during a blocked pipe
    // write and process teardown.
    if !stream.is_terminal() {
        #[cfg(windows)]
        let handle = stream.as_handle().try_clone_to_owned()?;
        #[cfg(unix)]
        let handle = stream.as_fd().try_clone_to_owned()?;
        return Ok(Box::new(std::fs::File::from(handle)));
    }
    Ok(Box::new(stream))
}

#[cfg(not(any(unix, windows)))]
fn process_stream(stream: impl Write + 'static) -> io::Result<Box<dyn Write>> {
    Ok(Box::new(stream))
}

enum LineTarget<'a> {
    Injected(&'a mut dyn Write),
    Process(ProcessOutput),
}

trait EventOutput {
    fn event(&mut self, event: &serde_json::Value, until: Instant) -> Result<(), CliError>;
}

struct CliOutput<'a> {
    stream: LineTarget<'a>,
    deadline: Instant,
    command: Option<String>,
    style: Style,
    limit: Option<u64>,
    // Set before calling an arbitrary writer. A panic may have written a prefix.
    in_line: bool,
    broken: bool,
    final_sent: bool,
}

impl CliOutput<'_> {
    fn line(&mut self, bytes: Vec<u8>, final_line: bool, until: Instant) -> Result<(), CliError> {
        let failed = || {
            CliError::cli(
                CliErrorCode::Internal,
                "The output stream could not accept a complete document.",
            )
        };
        if self.broken || self.in_line || self.final_sent {
            return Err(failed());
        }
        self.in_line = true;
        let result = match &mut self.stream {
            LineTarget::Injected(writer) => writer.write_all(&bytes).and_then(|()| writer.flush()),
            LineTarget::Process(writer) => writer.write_line(bytes, until),
        };
        if result.is_err() {
            self.broken = true;
            return Err(failed());
        }
        self.in_line = false;
        self.final_sent = final_line;
        Ok(())
    }
    fn finish(&mut self, response: Response) -> u8 {
        if self.broken || self.in_line || self.final_sent {
            return ExitStatus::Internal.code();
        }
        let written = output::finish(response, self.command.as_deref(), self.style, self.limit);
        if self
            .line(written.bytes, true, self.deadline + OUTPUT_FINISH_GRACE)
            .is_err()
        {
            ExitStatus::Internal.code()
        } else {
            written.exit.code()
        }
    }
}

impl EventOutput for CliOutput<'_> {
    fn event(&mut self, event: &serde_json::Value, until: Instant) -> Result<(), CliError> {
        let mut bytes = serde_json::to_vec(event).expect("event JSON");
        if !self.style.utf8 {
            bytes = output::ascii_escape(bytes);
        }
        bytes.push(b'\n');
        if self.limit.is_some_and(|limit| bytes.len() as u64 > limit) {
            return Err(CliError::cli(
                CliErrorCode::OutputTooLarge,
                "A stream event exceeds --max-bytes.",
            ));
        }
        self.line(bytes, false, until.min(self.deadline))
    }
}

fn guarded_output(stdout: &mut dyn Write, run: impl FnOnce(&mut CliOutput<'_>) -> u8) -> u8 {
    guarded_target(LineTarget::Injected(stdout), run)
}
fn guarded_target(target: LineTarget<'_>, run: impl FnOnce(&mut CliOutput<'_>) -> u8) -> u8 {
    let mut out = CliOutput {
        stream: target,
        deadline: Instant::now() + DEFAULT_TIMEOUT,
        command: None,
        style: Style::default(),
        limit: None,
        in_line: false,
        broken: false,
        final_sent: false,
    };
    match panic::catch_unwind(AssertUnwindSafe(|| run(&mut out))) {
        Ok(code) => code,
        Err(payload) => {
            if !out.in_line && !out.broken && !out.final_sent {
                let error = CliError::cli(
                    CliErrorCode::Internal,
                    format!(
                        "the command line failed: {}",
                        panic_message(payload.as_ref())
                    ),
                );
                let _ =
                    panic::catch_unwind(AssertUnwindSafe(|| out.finish(Response::failure(error))));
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
    out: &mut CliOutput<'_>,
    stderr: &mut dyn Write,
    cancel: &dyn Fn() -> bool,
) -> u8 {
    let started = Instant::now();
    // Recover valid output preferences even if another argument fails to parse.
    let raw: Vec<_> = arguments.iter().filter_map(|arg| arg.to_str()).collect();
    out.style = Style {
        utf8: raw.contains(&"--utf8"),
        pretty: raw.contains(&"--pretty")
            && !raw.contains(&"--stream")
            && !raw.starts_with(&["watch", "events"]),
    };
    out.limit = raw
        .iter()
        .enumerate()
        .filter_map(|(i, arg)| {
            let value = arg.strip_prefix("--max-bytes=").or_else(|| {
                (*arg == "--max-bytes")
                    .then(|| raw.get(i + 1).copied())
                    .flatten()
            })?;
            value
                .parse::<u64>()
                .ok()
                .filter(|n| (1024..=67_108_864).contains(n))
        })
        .min();
    // Usage errors also respect a valid timeout when a different option is refused.
    if let Some(timeout) = raw
        .iter()
        .enumerate()
        .filter_map(|(i, arg)| {
            let text = if *arg == "--timeout" {
                raw.get(i + 1).copied()
            } else {
                arg.strip_prefix("--timeout=")
            }?;
            args::parse_duration(text)
                .ok()
                .filter(|d| (Duration::from_secs(1)..=Duration::from_secs(86400)).contains(d))
        })
        .min()
    {
        out.deadline = started + timeout;
    }
    let words = match args::text_arguments(arguments) {
        Ok(w) => w,
        Err(e) => return out.finish(Response::failure(e)),
    };
    let (spec, rest) = match args::resolve(words) {
        Ok(r) => r,
        Err(e) => return out.finish(Response::failure(e)),
    };
    out.command = Some(spec.path());
    if out.limit.is_none() && spec.option("--max-bytes").is_some() {
        out.limit = Some(65536);
    }
    let parsed = match args::parse(spec, rest) {
        Ok(p) => p,
        Err(e) => return out.finish(Response::failure(e)),
    };
    out.limit = parsed
        .accepts("--max-bytes")
        .then(|| parsed.integer("--max-bytes"));
    out.style = Style {
        utf8: parsed.flag("--utf8"),
        pretty: parsed.flag("--pretty")
            && !parsed.flag("--stream")
            && spec.id != spec::CommandId::WatchEvents,
    };
    let call = Invocation {
        args: parsed,
        package,
        started,
    };
    out.deadline = call.deadline();
    let mut progress = Progress {
        stdout: Some(out),
        stderr,
        verbose: call.args.flag("--verbose"),
        cancel: matches!(
            spec.id,
            spec::CommandId::WatchEvents | spec::CommandId::WatchWait
        )
        .then_some(cancel),
    };
    match commands::run(&call, &mut progress) {
        Outcome::Text(text) => {
            if out
                .line(text.into_bytes(), true, out.deadline + OUTPUT_FINISH_GRACE)
                .is_ok()
            {
                0
            } else {
                1
            }
        }
        Outcome::Exit(exit) => exit.code(),
        Outcome::Document(response) => out.finish(response),
    }
}

#[cfg(test)]
mod writer_tests {
    use super::*;
    use serde_json::{Value, json};
    #[test]
    fn a_panic_at_an_event_boundary_finishes_with_the_named_styled_error() {
        let mut bytes = Vec::new();
        let exit = guarded_output(&mut bytes, |out| {
            out.command = Some("watch events".into());
            out.style.utf8 = true;
            out.limit = Some(1024);
            out.event(&json!({"tick":1}), Instant::now() + DEFAULT_TIMEOUT)
                .unwrap();
            panic!("消息");
        });
        assert_eq!(exit, 1);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("消息"));
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["command"], "watch events");
        assert_eq!(lines[1]["error"]["code"], "INTERNAL");
    }

    struct ShortWriter {
        bytes: Vec<u8>,
        panic: bool,
    }
    impl Write for ShortWriter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.bytes.is_empty() {
                self.bytes.extend_from_slice(&b[..3]);
                return Ok(3);
            }
            if self.panic {
                panic!("writer failed");
            }
            Err(std::io::Error::other("broken pipe"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_writer_accepting_only_short_prefixes_finishes_each_line_once() {
        struct Short(Vec<u8>);
        impl Write for Short {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                let n = b.len().min(3);
                self.0.extend_from_slice(&b[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut sink = Short(Vec::new());
        assert_eq!(
            guarded_output(&mut sink, |o| {
                o.command = Some("watch events".into());
                o.event(&json!({"event":"record"}), Instant::now() + DEFAULT_TIMEOUT)
                    .unwrap();
                o.finish(Response::success(output::Payload::plain(
                    json!({"events":1}),
                )))
            }),
            0
        );
        let lines: Vec<Value> = std::str::from_utf8(&sink.0)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[1]["ok"].as_bool().unwrap());
    }

    #[test]
    fn a_partial_event_followed_by_an_error_or_panic_never_gets_an_appended_document() {
        for panic in [false, true] {
            let mut writer = ShortWriter {
                bytes: Vec::new(),
                panic,
            };
            let exit = guarded_output(&mut writer, |out| {
                let err = out
                    .event(&json!({"event":"tick"}), Instant::now() + DEFAULT_TIMEOUT)
                    .unwrap_err();
                out.finish(Response::failure(err))
            });
            assert_eq!(exit, 1);
            assert_eq!(writer.bytes, b"{\"e");
        }
    }

    #[test]
    fn usage_timeout_and_event_limits_include_the_newline_and_escaped_bytes() {
        let package = CliPackage::from_executable("RBCSP.exe");
        let mut bytes = Vec::new();
        let exit = run_cli_with(
            vec![
                "watch".into(),
                "wait".into(),
                "--max-bytes".into(),
                "1024".into(),
                "超".repeat(3000).into(),
            ],
            &package,
            &mut bytes,
            &mut Vec::new(),
        );
        assert_eq!(exit, 2);
        assert!(bytes.len() <= 1024);
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
            "USAGE_ERROR"
        );
        let mut bytes = Vec::new();
        let exit = guarded_output(&mut bytes, |out| {
            out.command = Some("watch wait".into());
            out.limit = Some(1024);
            let err = out
                .event(
                    &json!({"type":"测试".repeat(1000)}),
                    Instant::now() + DEFAULT_TIMEOUT,
                )
                .unwrap_err();
            out.finish(Response::failure(err))
        });
        assert_eq!(exit, 4);
        assert!(bytes.len() <= 1024);
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
            "OUTPUT_TOO_LARGE"
        );
        let rows: Vec<_> = (0..100)
            .map(|n| json!({"section":n,"observed":"row".repeat(30)}))
            .collect();
        let err = CliError::cli(CliErrorCode::WaitTimeout, "Watch timed out.")
            .with_data(json!({"sections":rows}));
        let written = output::finish(
            Response::failure(err),
            Some("watch wait"),
            Style::default(),
            Some(1024),
        );
        assert!(written.bytes.len() <= 1024);
        assert_eq!(written.exit.code(), 7);
        let doc: Value = serde_json::from_slice(&written.bytes).unwrap();
        let n = doc["data"]["sections"].as_array().unwrap().len();
        assert!(n > 0 && n < 100);
        assert_eq!(doc["data"]["truncated"]["omitted"], 100 - n);
    }
}
