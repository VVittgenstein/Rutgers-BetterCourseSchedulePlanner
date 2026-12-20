//! RBCSP.exe as a process: the command line, and the headless instance it
//! starts in the background.
//!
//! Every test copies the built binary into a package folder of its own under
//! the system temporary directory, as RBCSP.exe, and runs it there with
//! `BCSP_CI_NO_RUTGERS=1`, so an instance never reaches Rutgers, and
//! `RBCSP_SKIP_BROWSER_LAUNCH=1`. An instance a test starts is stopped by a
//! guard: `instance stop` first, and its process ID if that leaves a record
//! behind -- the ID the test learnt, or else the one `instance status`
//! reports.
//!
//! Output is read through pipes, and every read must reach the end of the
//! pipe within 10 seconds of the command exiting. A background instance that
//! inherited the command's pipe would hold it open for as long as it runs;
//! that is the failure these tests exist to catch.

use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// How long after a command exits its output pipes must have closed.
const PIPE_CLOSE_LIMIT: Duration = Duration::from_secs(10);

/// How long a started instance is watched for an attempt to reach Rutgers.
/// Without `BCSP_CI_NO_RUTGERS=1` an instance begins its first discovery of
/// the Rutgers catalog as it starts, and that request ends within 20 s
/// (DISCOVERY_TOTAL_TIMEOUT in bcsp-rutgers-client), answered or failed;
/// either way the attempt shows as discovery.latestAttempt.
const NO_UPSTREAM_OBSERVATION: Duration = Duration::from_secs(21);

/// A package folder holding a copy of the binary as RBCSP.exe.
struct Package {
    directory: PathBuf,
    root: PathBuf,
    executable: PathBuf,
}

impl Package {
    fn new(label: &str) -> Self {
        // A space in the path, as under Program Files.
        Self::in_folder(label, "RBCSP package")
    }

    /// A package in `folder`, under a directory of its own.
    fn in_folder(label: &str, folder: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "rbcsp-cli-process-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        Self::at(directory, folder)
    }

    /// Another package in `folder`, beside `other` under the same directory.
    fn beside(other: &Self, folder: &str) -> Self {
        Self::at(other.directory.clone(), folder)
    }

    fn at(directory: PathBuf, folder: &str) -> Self {
        let root = directory.join(folder);
        fs::create_dir_all(&root).unwrap();
        let executable = root.join("RBCSP.exe");
        fs::copy(env!("CARGO_BIN_EXE_bcsp-local"), &executable).unwrap();
        Self {
            directory,
            root,
            executable,
        }
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    fn lock(&self) -> PathBuf {
        self.data().join("rbcsp.instance.lock")
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(&self.executable);
        command
            .args(arguments)
            .current_dir(&self.root)
            .env("BCSP_CI_NO_RUTGERS", "1")
            .env("RBCSP_SKIP_BROWSER_LAUNCH", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn spawn(&self, arguments: &[&str]) -> Child {
        self.command(arguments).spawn().expect("RBCSP.exe starts")
    }

    fn run(&self, arguments: &[&str]) -> Ran {
        finish(self.spawn(arguments), arguments)
    }
}

impl Drop for Package {
    fn drop(&mut self) {
        // Windows may hold the files of a process that just exited for a
        // moment longer.
        for _ in 0..50 {
            if fs::remove_dir_all(&self.directory).is_ok() || !self.directory.exists() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(
            std::thread::panicking(),
            "could not remove {}",
            self.directory.display()
        );
    }
}

/// What one command wrote, its exit code, and how long its pipes stayed open
/// after it exited.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    pipes_closed_after: Duration,
}

impl Ran {
    fn document(&self) -> Value {
        assert!(self.stdout.ends_with('\n'), "{}", self.stdout);
        assert_eq!(self.stdout.matches('\n').count(), 1, "{}", self.stdout);
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|error| panic!("{error}: {}", self.stdout))
    }

    fn ok(&self, arguments: &[&str]) -> Value {
        assert_eq!(
            self.code,
            Some(0),
            "{arguments:?}: {}\n{}",
            self.stdout,
            self.stderr
        );
        assert!(self.stderr.is_empty(), "{arguments:?}: {}", self.stderr);
        let document = self.document();
        assert_eq!(document["ok"], true, "{arguments:?}");
        document
    }
}

/// Waits for `child` to exit, then for both of its output pipes to reach
/// their end.
///
/// # Panics
///
/// When a pipe is still open [`PIPE_CLOSE_LIMIT`] after the exit: some other
/// process holds its writing end.
fn wait_child(child: &mut Child, limit: Duration) -> std::io::Result<std::process::ExitStatus> {
    let until = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= until {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let pid = child.id();
    let _ = child.kill();
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if child.try_wait()?.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("PID {pid} exceeded {limit:?} and was terminated"),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(std::io::Error::other(format!(
        "PID {pid} was still running after termination"
    )))
}

fn bounded_status(
    command: &mut Command,
    limit: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    wait_child(&mut command.spawn()?, limit)
}

fn finish(mut child: Child, arguments: &[&str]) -> Ran {
    let (sender, receiver) = mpsc::channel();
    for (name, mut pipe) in [
        (
            "stdout",
            Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>,
        ),
        (
            "stderr",
            Box::new(child.stderr.take().unwrap()) as Box<dyn Read + Send>,
        ),
    ] {
        let sender = sender.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = sender.send((name, bytes, Instant::now()));
        });
    }
    let status = wait_child(&mut child, Duration::from_secs(110))
        .unwrap_or_else(|e| panic!("{arguments:?}: {e}"));
    let exited = Instant::now();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut closed = exited;
    for _ in 0..2 {
        let left = PIPE_CLOSE_LIMIT.saturating_sub(exited.elapsed());
        let (name, bytes, at) = receiver.recv_timeout(left).unwrap_or_else(|_| {
            panic!(
                "{arguments:?}: an output pipe was still open {} s after RBCSP.exe exited; \
                 a process it started holds it",
                PIPE_CLOSE_LIMIT.as_secs()
            )
        });
        closed = closed.max(at);
        if name == "stdout" {
            stdout = bytes;
        } else {
            stderr = bytes;
        }
    }
    Ran {
        code: status.code(),
        stdout: String::from_utf8(stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(stderr).expect("stderr is UTF-8"),
        pipes_closed_after: closed.saturating_duration_since(exited),
    }
}

/// Stops the instance of a package when dropped, however the test ended.
struct InstanceGuard<'a> {
    package: &'a Package,
    /// A directly launched runtime stays attached to its OS child handle.
    direct: Option<Child>,
    /// A detached PID is only a candidate until its executable path is verified.
    pid: Option<u64>,
}

impl<'a> InstanceGuard<'a> {
    const fn new(package: &'a Package) -> Self {
        Self {
            package,
            direct: None,
            pid: None,
        }
    }
}

impl InstanceGuard<'_> {
    fn after_stop(&mut self, stopped: bool) -> Result<(), String> {
        let lock = self.package.lock();
        if let Some(child) = self.direct.as_mut() {
            if child.try_wait().map_err(|e| e.to_string())?.is_none() {
                if !stopped {
                    child
                        .kill()
                        .map_err(|e| format!("terminating owned child {}: {e}", child.id()))?;
                }
                wait_child(child, Duration::from_secs(8)).map_err(|e| e.to_string())?;
            }
        } else {
            let pid = self.pid.or_else(|| {
                if !stopped || lock.exists() {
                    reported_pid(self.package)
                } else {
                    None
                }
            });
            if let Some(pid) = pid
                && process_running(pid).map_err(|e| format!("querying PID {pid}: {e}"))?
            {
                let owned =
                    reap_background(self.package, pid, stopped).map_err(|e| e.to_string())?;
                if !owned && (!stopped || lock.exists()) {
                    return Err(format!(
                        "PID {pid} belongs to another executable; package cleanup is unconfirmed"
                    ));
                }
            }
        }
        if lock.exists() {
            return Err(format!("instance lock remains at {}", lock.display()));
        }
        if !stopped {
            return Err("instance stop did not exit successfully".into());
        }
        Ok(())
    }
}

impl Drop for InstanceGuard<'_> {
    fn drop(&mut self) {
        let stop = bounded_status(
            self.package
                .command(&[
                    "instance",
                    "stop",
                    "--force",
                    "--wait",
                    "20s",
                    "--timeout",
                    "30s",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
            Duration::from_secs(35),
        );
        if let Err(reason) = self.after_stop(stop.as_ref().is_ok_and(|s| s.success())) {
            let message = format!("process cleanup failed ({stop:?}): {reason}");
            if thread::panicking() {
                let _ = writeln!(io::stderr().lock(), "{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

fn reported_pid(package: &Package) -> Option<u64> {
    let mut child = package
        .command(&[
            "instance",
            "status",
            "--timeout",
            "5s",
            "--max-bytes",
            "1024",
        ])
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let (send, recv) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut output = Vec::new();
        if pipe.read_to_end(&mut output).is_ok() {
            let _ = send.send(output);
        }
    });
    if !wait_child(&mut child, Duration::from_secs(8))
        .ok()?
        .success()
    {
        return None;
    }
    let bytes = recv.recv_timeout(Duration::from_secs(2)).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    if doc["ok"] == true && doc["data"]["running"] == true {
        doc["data"]["pid"].as_u64()
    } else {
        None
    }
}

/// Pin the OS process identity before examining its executable. The same
/// handle is used for the wait and any forced termination, across PID reuse.
/// An unavailable ownership check fails closed.
fn reap_background(package: &Package, pid: u64, graceful: bool) -> io::Result<bool> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile","-NonInteractive","-Command",r#"
$ErrorActionPreference='Stop'
try {$p=[Diagnostics.Process]::GetProcessById([int]$env:RBCSP_TEST_PID)}
catch [ArgumentException] {exit 0}
catch {exit 4}
try {
    $null=$p.Handle
    if($p.HasExited){exit 0}
    $actual=[IO.Path]::GetFullPath($p.MainModule.FileName)
    if(-not [String]::Equals($actual,$env:RBCSP_TEST_EXECUTABLE,[StringComparison]::Ordinal)){exit 3}
    if(-not $p.WaitForExit([int]$env:RBCSP_TEST_GRACE_MS)){
        $p.Kill()
        if(-not $p.WaitForExit(5000)){exit 4}
    }
} catch {
    if($p.HasExited){exit 0}
    exit 4
} finally {$p.Dispose()}
exit 0"#]);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("python3");
        c.args([
            "-c",
            r#"import os, select, signal, sys
pid = int(os.environ["RBCSP_TEST_PID"])
try:
    fd = os.pidfd_open(pid)
except ProcessLookupError:
    sys.exit(0)
try:
    poll = select.poll()
    poll.register(fd, select.POLLIN)
    if poll.poll(0):
        sys.exit(0)
    try:
        actual = os.readlink(f"/proc/{pid}/exe")
    except FileNotFoundError:
        sys.exit(0 if poll.poll(0) else 4)
    if actual != os.path.realpath(os.environ["RBCSP_TEST_EXECUTABLE"]):
        sys.exit(3)
    if not poll.poll(int(os.environ["RBCSP_TEST_GRACE_MS"])):
        try:
            signal.pidfd_send_signal(fd, signal.SIGKILL)
        except ProcessLookupError:
            pass
        if not poll.poll(5000):
            sys.exit(4)
finally:
    os.close(fd)"#,
        ]);
        c
    };
    #[cfg(any(windows, target_os = "linux"))]
    {
        let status = bounded_status(
            cmd.env("RBCSP_TEST_PID", pid.to_string())
                .env("RBCSP_TEST_EXECUTABLE", &package.executable)
                .env("RBCSP_TEST_GRACE_MS", if graceful { "2500" } else { "0" })
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
            Duration::from_secs(12),
        )?;
        match status.code() {
            Some(0) => Ok(true),
            Some(3) => Ok(false),
            _ => Err(io::Error::other(format!(
                "could not verify or reap PID {pid}: {status}"
            ))),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (package, graceful);
        Err(io::Error::other(format!(
            "no verified process handle for detached PID {pid}"
        )))
    }
}

/// Whether process `pid` is running. The CSV row of a running process holds
/// its ID in quotes; the message for none is localized, so it is not read.
#[cfg(windows)]
fn process_running(pid: u64) -> io::Result<bool> {
    let mut child = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let status = wait_child(&mut child, Duration::from_secs(5))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "tasklist for PID {pid} exited with {status}"
        )));
    }
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing tasklist stdout"))?
        .read_to_end(&mut output)?;
    Ok(String::from_utf8_lossy(&output).contains(&format!("\"{pid}\"")))
}

#[cfg(not(windows))]
fn process_running(pid: u64) -> io::Result<bool> {
    bounded_status(
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        Duration::from_secs(5),
    )
    .map(|status| status.success())
}

/// A host-only GET to the instance at `origin`, read to the end.
fn get(origin: &str, path: &str) -> Value {
    let authority = origin.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(authority).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    std::io::Write::write_all(
        &mut stream,
        format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    serde_json::from_str::<Value>(body).unwrap()["data"].clone()
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// (a) help, describe and version answer with exit 0 and start nothing.
#[test]
fn help_describe_and_version_answer_without_an_instance() {
    let package = Package::new("no-instance");

    let help = package.run(&["help"]);
    assert_eq!(help.code, Some(0));
    assert!(help.stderr.is_empty());
    assert!(
        help.stdout
            .starts_with("Running RBCSP.exe with no arguments")
    );

    let pull = package.run(&["help", "terms", "pull"]);
    assert_eq!(pull.code, Some(0));
    let text = pull.stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("the current term and the next two terms"));
    assert!(text.contains("an earlier term of its window"));

    let describe = package.run(&["describe"]).ok(&["describe"]);
    let commands: Vec<&str> = describe["data"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["path"].as_str().unwrap())
        .collect();
    assert!(commands.contains(&"instance start") && commands.contains(&"serve"));

    for arguments in [&["version"][..], &["--version"][..]] {
        let version = package.run(arguments).ok(arguments);
        assert_eq!(version["data"]["release"], env!("CARGO_PKG_VERSION"));
        assert_eq!(version["data"]["cliContract"], 1);
    }

    let status = package
        .run(&["instance", "status"])
        .ok(&["instance", "status"]);
    assert_eq!(status["data"]["running"], false);
    assert_eq!(status["data"]["lockRecord"], "ABSENT");

    assert!(
        !package.data().exists(),
        "help, describe, version and status create no data folder and no lock"
    );
}

/// (b) A command line that names nothing exits 2 with one document and an
/// empty stderr.
#[test]
fn an_unknown_command_exits_2_with_one_document_and_no_stderr() {
    let package = Package::new("unknown");
    for (arguments, code) in [
        (&["nosuchcommand"][..], "UNKNOWN_COMMAND"),
        (&["instance", "launch"][..], "UNKNOWN_COMMAND"),
        (&["--bogus"][..], "USAGE_ERROR"),
        (&["serve"][..], "USAGE_ERROR"),
        (
            &["instance", "start", "--idle-exit", "2s"][..],
            "USAGE_ERROR",
        ),
    ] {
        let ran = package.run(arguments);
        assert_eq!(ran.code, Some(2), "{arguments:?}: {}", ran.stdout);
        assert!(ran.stderr.is_empty(), "{arguments:?}: {}", ran.stderr);
        let document = ran.document();
        assert_eq!(document["ok"], false);
        assert_eq!(document["error"]["code"], code, "{arguments:?}");
    }
    assert!(!package.data().exists(), "nothing was started");
}

/// (c) `instance start` returns, and its pipes close, while the instance it
/// started keeps running; (d) the instance is headless, got the idle period
/// asked for, and runs without reaching Rutgers; (g) `instance stop` ends it
/// and its record goes.
#[test]
fn a_started_instance_outlives_the_command_and_stops_on_request() {
    let package = Package::new("lifecycle");
    let mut guard = InstanceGuard::new(&package);

    let arguments = ["instance", "start", "--idle-exit", "300s"];
    let started = package.run(&arguments);
    let start_returned = Instant::now();
    let start = started.ok(&arguments);
    let data = &start["data"];
    guard.pid = data["pid"].as_u64();
    assert!(
        started.pipes_closed_after < PIPE_CLOSE_LIMIT,
        "the pipes closed {:?} after the command exited",
        started.pipes_closed_after
    );
    assert_eq!(data["launchedByThisCall"], true);
    assert_eq!(data["mode"], "HEADLESS");
    assert_eq!(data["lifecycle"], "RUNNING");
    assert!(data["waitedMilliseconds"].as_u64().is_some());
    assert_eq!(start["meta"]["instance"]["launchedByThisCall"], true);
    let pid = guard.pid.expect("a process ID");
    assert_ne!(pid, u64::from(std::process::id()));
    assert!(process_running(pid).unwrap());

    // Still there after the command has gone, as the same process.
    let asked = package.run(&["instance", "status"]);
    assert!(!asked.stdout.contains("sessionNonce"));
    let status = asked.ok(&["instance", "status"]);
    let report = &status["data"];
    assert_eq!(report["running"], true);
    assert_eq!(report["pid"], pid);
    assert_eq!(report["mode"], "HEADLESS");
    assert_eq!(report["idleExit"]["afterSeconds"], 300);
    assert!(report["idleExit"]["dueAt"].is_string());

    // A second serve --headless defers to it: exit 0, nothing written.
    let deferred = package.run(&["serve", "--headless"]);
    assert_eq!(deferred.code, Some(0), "{}", deferred.stderr);
    assert!(deferred.stdout.is_empty() && deferred.stderr.is_empty());

    // The instance runs with the environment of the command that started
    // it: BCSP_CI_NO_RUTGERS=1 leaves its refresh stopped. Watched for
    // longer than a first discovery of the Rutgers catalog can take, no
    // attempt shows, no work is under way and nothing is reported failing.
    let origin = report["origin"].as_str().unwrap();
    loop {
        let service = get(origin, "/api/v1/service/status");
        assert!(
            service["discovery"]["latestAttempt"].is_null(),
            "{}",
            service["discovery"]
        );
        assert_eq!(service["operations"], serde_json::json!([]), "{service}");
        assert_eq!(service["issues"], serde_json::json!([]), "{service}");
        if start_returned.elapsed() >= NO_UPSTREAM_OBSERVATION {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }

    let status = package
        .run(&["service", "status", "--view", "full", "--no-start"])
        .ok(&["service", "status"]);
    let data = &status["data"];
    let terms = data["termWindow"]["visibleTerms"].as_array().unwrap();
    assert_eq!(terms.len(), 5);
    assert_eq!(data["targets"].as_array().unwrap().len(), 15);
    assert_eq!(data["automaticTermSummaries"].as_array().unwrap().len(), 3);
    for (term, offset) in terms.iter().zip(-2..=2) {
        assert_eq!(term["relativeOffset"], offset);
        assert_eq!(term["autoManaged"], offset >= 0);
        assert_eq!(term["manualPullAllowed"], offset < 0);
        assert_eq!(term["watchable"], offset >= 0);
    }
    // Offline discovery has no publication evidence for either historical term.
    for term in &terms[..2] {
        let pull = package.run(&[
            "terms",
            "pull",
            term["term"].as_str().unwrap(),
            "--no-start",
        ]);
        assert_eq!(pull.code, Some(4), "{}", pull.stdout);
        assert_eq!(pull.document()["error"]["code"], "TERM_NOT_PUBLISHED");
    }

    for (words, path) in [
        (
            &["filters", "schema", "--no-start"][..],
            &["filters", "schema"][..],
        ),
        (&["history", "--no-start"], &["history"]),
        (
            &["settings", "get", "--view", "full", "--no-start"],
            &["settings", "get"],
        ),
        (
            &["watch", "add", "current/NB/12345", "--no-start"],
            &["watch", "add"],
        ),
        (&["watch", "list", "--no-start"], &["watch", "list"]),
        (
            &["watch", "remove", "current/NB/12345", "--no-start"],
            &["watch", "remove"],
        ),
        (&["watch", "ack", "--all", "--no-start"], &["watch", "ack"]),
    ] {
        package.run(words).ok(path);
    }
    let events = package.run(&["watch", "events", "--timeout", "1s", "--no-start"]);
    assert_eq!(events.code, Some(0), "{}", events.stdout);
    let last: Value = serde_json::from_str(events.stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["data"]["result"], "COMPLETED");
    let refused = package.run(&["watch", "wait", "fall-2020/NB/12345", "--no-start"]);
    assert_eq!(refused.code, Some(4));
    assert_eq!(refused.document()["error"]["code"], "NOT_WATCHABLE");

    let stop = package.run(&["instance", "stop"]).ok(&["instance", "stop"]);
    assert_eq!(stop["data"]["stopped"], true);
    assert!(!package.lock().exists(), "the instance removed its record");
    assert!(
        wait_until(Duration::from_secs(10), || !process_running(pid).unwrap()),
        "the instance process ended"
    );
    let status = package
        .run(&["instance", "status"])
        .ok(&["instance", "status"]);
    assert_eq!(status["data"]["running"], false);
    assert_eq!(status["data"]["lockRecord"], "ABSENT");
}

/// (e) Three starts at once end with one instance, which all three report.
#[test]
fn concurrent_starts_share_one_instance() {
    let package = Package::new("concurrent");
    let mut guard = InstanceGuard::new(&package);
    let arguments = ["instance", "start"];
    let children: Vec<Child> = (0..3).map(|_| package.spawn(&arguments)).collect();
    let documents: Vec<Value> = children
        .into_iter()
        .map(|child| finish(child, &arguments).ok(&arguments))
        .collect();
    let pids: Vec<u64> = documents
        .iter()
        .map(|document| document["data"]["pid"].as_u64().unwrap())
        .collect();
    guard.pid = Some(pids[0]);
    assert!(pids.iter().all(|pid| *pid == pids[0]), "{pids:?}");
    assert!(
        documents
            .iter()
            .any(|document| document["data"]["launchedByThisCall"] == true),
        "one of them started it"
    );
}

/// A package folder with brackets in its name, beside a folder those
/// brackets would match as a wildcard and that holds another copy: the
/// instance starts from its own folder, and the other package is left alone.
#[test]
fn a_package_folder_named_with_brackets_starts_its_own_instance() {
    let package = Package::in_folder("brackets", "RBCSP [1]");
    let sibling = Package::beside(&package, "RBCSP 1");
    let mut guard = InstanceGuard::new(&package);
    let _sibling_guard = InstanceGuard::new(&sibling);
    let arguments = [
        "instance",
        "start",
        "--idle-exit",
        "60s",
        "--start-timeout",
        "30s",
    ];
    let start = package.run(&arguments).ok(&arguments);
    guard.pid = start["data"]["pid"].as_u64();
    assert_eq!(start["data"]["launchedByThisCall"], true);
    assert_eq!(start["data"]["mode"], "HEADLESS");
    assert!(package.lock().exists(), "the instance took its own package");
    assert!(
        !sibling.data().exists(),
        "the other package was not started"
    );

    let stop = package.run(&["instance", "stop"]).ok(&["instance", "stop"]);
    assert_eq!(stop["data"]["stopped"], true);
    assert!(!package.lock().exists());
}

/// (f) A headless instance nobody uses exits by itself after its idle
/// period, through the ordered shutdown that removes its record.
#[test]
fn a_headless_instance_exits_by_itself_after_its_idle_period() {
    let package = Package::new("idle");
    let mut guard = InstanceGuard::new(&package);
    let arguments = ["instance", "start", "--idle-exit", "5s"];
    let start = package.run(&arguments).ok(&arguments);
    let pid = start["data"]["pid"].as_u64().unwrap();
    guard.pid = Some(pid);
    assert_eq!(start["data"]["idleExit"]["afterSeconds"], 5);
    assert!(package.lock().exists());

    // Watched through the file system only: asking the instance would be a
    // request, and a request starts the idle period again.
    let began = Instant::now();
    assert!(
        wait_until(Duration::from_secs(60), || !package.lock().exists()),
        "the record was still there after 60 s"
    );
    assert!(
        began.elapsed() >= Duration::from_secs(4),
        "the instance exited after {:?}, before its idle period",
        began.elapsed()
    );
    assert!(
        wait_until(Duration::from_secs(10), || !process_running(pid).unwrap()),
        "the instance process ended"
    );
    let status = package
        .run(&["instance", "status"])
        .ok(&["instance", "status"]);
    assert_eq!(status["data"]["lockRecord"], "ABSENT");
}

/// With no arguments RBCSP.exe is still the program a person starts: the
/// browser runtime, which `instance stop` can end like any other.
#[test]
fn no_arguments_still_starts_the_browser_runtime() {
    let package = Package::new("browser");
    let mut guard = InstanceGuard::new(&package);
    let program = package
        .command(&[])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("RBCSP.exe starts");
    // Known at once: a browser runtime never exits by itself, so the guard
    // must be able to end it even if it never answers.
    let program = guard.direct.insert(program);
    let mut report = Value::Null;
    assert!(
        wait_until(Duration::from_secs(60), || {
            let ran = package.run(&["instance", "status"]);
            report = ran.document()["data"].clone();
            report["running"] == true
        }),
        "the runtime never answered: {report}"
    );
    assert_eq!(report["pid"], program.id());
    assert_eq!(report["mode"], "BROWSER");
    assert!(report["idleExit"].is_null());

    let second = package.run(&[]);
    assert_eq!(second.code, Some(0), "{}", second.stderr);
    let entry_url = format!("{}/", report["origin"].as_str().unwrap());
    assert!(
        second.stdout.lines().any(|line| line.ends_with(&entry_url)),
        "{}",
        second.stdout
    );
    let reused = package.run(&["instance", "status"]).document();
    assert_eq!(reused["data"]["pid"], program.id());
    assert_eq!(reused["data"]["mode"], "BROWSER");

    let stop = package.run(&["instance", "stop"]).ok(&["instance", "stop"]);
    assert_eq!(stop["data"]["stopped"], true);
    let exited = wait_until(Duration::from_secs(15), || {
        program.try_wait().is_ok_and(|status| status.is_some())
    });
    assert!(exited, "the runtime exited after the stop");
    assert_eq!(
        wait_child(program, Duration::from_secs(15)).unwrap().code(),
        Some(0)
    );
}

#[test]
fn a_foreign_port_in_a_stale_record_cannot_mutate_or_stop_its_owner() {
    let a = Package::new("install-a");
    let b = Package::new("install-b");
    let mut b_guard = InstanceGuard::new(&b);
    let owner = b.run(&["instance", "start"]).ok(&["instance", "start"]);
    b_guard.pid = owner["data"]["pid"].as_u64();
    let key = "92026/NB/12345";
    b.run(&["watch", "add", key]).ok(&["watch", "add"]);
    let state = || {
        b.run(&[
            "watch",
            "list",
            "--include-removed",
            "--view",
            "full",
            "--no-start",
        ])
        .document()["data"]["entries"]
            .clone()
    };
    let before = state();
    fs::create_dir(a.data()).unwrap();
    fs::write(a.lock(), fs::read(b.lock()).unwrap()).unwrap();
    let foreign = a.run(&["instance", "status"]).document();
    assert_eq!(foreign["data"]["running"], false);
    assert_eq!(foreign["data"]["lockRecord"], "FOREIGN_PACKAGE");
    for verb in ["add", "remove"] {
        assert_eq!(a.run(&["watch", verb, key, "--no-start"]).code, Some(3));
        assert_eq!(state(), before);
    }
    assert_eq!(
        a.run(&["instance", "stop", "--force"]).document()["data"]["stopped"],
        false
    );
    let mut a_guard = InstanceGuard::new(&a);
    a.run(&["watch", "add", "92026/NB/54321"])
        .ok(&["watch", "add"]);
    a_guard.pid = a.run(&["instance", "status"]).document()["data"]["pid"].as_u64();
    assert!(a_guard.pid.is_some() && a_guard.pid != b_guard.pid);
    a.run(&["watch", "remove", key]).ok(&["watch", "remove"]);
    assert_eq!(state(), before);
}

#[test]
fn process_deadline_terminates_and_reaps_the_test_helper() {
    const FLAG: &str = "RBCSP_TEST_CHILD_WAIT";
    if std::env::var_os(FLAG).is_some() {
        thread::sleep(Duration::from_secs(10));
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "process_deadline_terminates_and_reaps_the_test_helper",
        ])
        .env(FLAG, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    assert_eq!(
        wait_child(&mut child, Duration::from_millis(100))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::TimedOut
    );
    assert!(child.try_wait().unwrap().is_some());
    assert!(!process_running(u64::from(pid)).unwrap());
}

fn full_pipe() -> (io::PipeReader, io::PipeWriter, u64) {
    let (mut reader, mut writer) = io::pipe().unwrap();
    let mut filler = writer.try_clone().unwrap();
    let written = std::sync::Arc::new(AtomicU64::new(0));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress = written.clone();
    let done = stop.clone();
    let fill = thread::spawn(move || {
        while !done.load(Ordering::Acquire) && filler.write_all(b"x").is_ok() {
            progress.fetch_add(1, Ordering::Release);
        }
    });
    let mut previous = 0;
    assert!(
        wait_until(Duration::from_secs(5), || {
            let current = written.load(Ordering::Acquire);
            let full = current >= 4096 && previous == current;
            previous = current;
            full
        }),
        "the filler did not reach the pipe capacity"
    );
    // End calibration and refill the freed space before launching the CLI.
    // Its stdout then has a full buffer and no competing writer.
    stop.store(true, Ordering::Release);
    let mut space = [0; 4096];
    reader.read_exact(&mut space).unwrap();
    assert!(wait_until(Duration::from_secs(3), || fill.is_finished()));
    fill.join().unwrap();
    let accepted = usize::try_from(written.load(Ordering::Acquire) - previous).unwrap();
    assert!(accepted <= space.len());
    writer.write_all(&space[accepted..]).unwrap();
    (reader, writer, previous)
}

#[test]
fn a_full_unread_stdout_pipe_does_not_outlive_the_command_deadline() {
    let package = Package::new("full-stdout");
    let mut guard = InstanceGuard::new(&package);
    guard.pid = package
        .run(&["instance", "start"])
        .ok(&["instance", "start"])["data"]["pid"]
        .as_u64();

    let (reader, writer, previous) = full_pipe();
    let started = Instant::now();
    let exit = bounded_status(
        package
            .command(&["watch", "events", "--no-start", "--timeout", "1s"])
            .stdout(Stdio::from(writer))
            .stderr(Stdio::null()),
        Duration::from_millis(2200),
    )
    .expect("the CLI must exit before the full-pipe deadline");
    let elapsed = started.elapsed();
    // Keep the read end open and entirely unread until the exit check is over.
    drop(reader);
    eprintln!("full stdout pipe: {previous} bytes, exit {exit:?}, elapsed {elapsed:?}");
    assert_eq!(exit.code(), Some(1), "blocked for {elapsed:?}");
}

#[test]
fn verbose_status_finishes_with_stderr_and_stdout_on_a_full_pipe() {
    let package = Package::new("full-verbose");
    let args = ["instance", "status", "--verbose", "--timeout", "1s"];
    let ordinary = package.run(&args);
    assert_eq!(ordinary.code, Some(0));
    assert!(ordinary.stderr.contains("reading the instance record"));

    let (reader, writer, capacity) = full_pipe();
    let limit = Duration::from_millis(2200);
    let started = Instant::now();
    let merged = bounded_status(
        package
            .command(&args)
            .stdout(Stdio::from(writer.try_clone().unwrap()))
            .stderr(Stdio::from(writer.try_clone().unwrap())),
        limit,
    )
    .expect("merged verbose output exceeded its deadline");
    let elapsed = started.elapsed();
    assert_eq!(merged.code(), Some(1));
    let diagnostics_only = bounded_status(
        package
            .command(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::from(writer)),
        limit,
    )
    .expect("a stalled progress note delayed the result");
    assert!(diagnostics_only.success());
    drop(reader);
    eprintln!("merged full pipe: {capacity} bytes, exit {merged:?} in {elapsed:?}");
}

#[cfg(windows)]
#[test]
fn a_tasklist_error_during_unwind_preserves_the_original_panic() {
    const CHILD: &str = "RBCSP_TEST_UNWIND_TASKLIST";
    if std::env::var_os(CHILD).is_some() {
        // An out-of-range PID makes the installed tasklist reject its filter.
        assert!(process_running(u64::MAX).is_err());
        let package = Package::new("unwind-tasklist");
        let original = std::panic::catch_unwind(|| {
            let mut guard = InstanceGuard::new(&package);
            guard.pid = Some(u64::MAX);
            panic!("original test panic");
        })
        .unwrap_err();
        assert_eq!(
            original.downcast_ref::<&str>(),
            Some(&"original test panic")
        );
        return;
    }
    // Isolate the guard so a second panic is observed as a failed child.
    let exit = bounded_status(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_tasklist_error_during_unwind_preserves_the_original_panic",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        Duration::from_secs(20),
    )
    .unwrap();
    assert!(exit.success(), "unwind child exited with {exit}");
}

#[test]
fn a_failed_stop_with_a_leftover_lock_and_no_pid_is_reported() {
    let package = Package::new("unknown-owner");
    fs::create_dir(package.data()).unwrap();
    fs::write(package.lock(), b"invalid record").unwrap();
    let mut guard = InstanceGuard::new(&package);
    assert!(
        guard
            .after_stop(false)
            .unwrap_err()
            .contains("lock remains")
    );
    fs::remove_file(package.lock()).unwrap();
}

#[test]
fn a_detached_pid_from_another_test_package_is_never_terminated() {
    let a = Package::new("guard-a");
    let b = Package::new("guard-b");
    let mut owner = InstanceGuard::new(&b);
    let start = b.run(&["instance", "start"]).ok(&["instance", "start"]);
    owner.pid = start["data"]["pid"].as_u64();
    // The fallback reads a plausible PID from an unverified legacy instance
    // report. Only the OS executable path can authorize any forced termination.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::create_dir(a.data()).unwrap();
    fs::write(
        a.lock(),
        format!("http://{}/\n", listener.local_addr().unwrap()),
    )
    .unwrap();
    let pid = owner.pid.unwrap();
    let mock = thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(7);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < until => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("status fixture: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut header = Vec::new();
        let mut byte = [0];
        while !header.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
            assert!(header.len() < 8192);
        }
        assert!(header.starts_with(b"GET /api/v1/local/instance "));
        let payload=serde_json::json!({"protocolVersion":1,"data":{"contractVersion":1,"mode":"HEADLESS","lifecycle":"RUNNING",
            "release":env!("CARGO_PKG_VERSION"),"pid":pid,"startedAt":"2026-11-20T00:00:00Z",
            "sessionNonce":"00000000-0000-4000-8000-000000000581","pages":0,"watchConnections":0,"idleExit":null}}).to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        )
        .unwrap();
    });
    let mut candidate = InstanceGuard::new(&a);
    let refusal = candidate.after_stop(false);
    fs::remove_file(a.lock()).unwrap();
    assert!(wait_until(Duration::from_secs(3), || mock.is_finished()));
    mock.join().unwrap();
    assert!(refusal.unwrap_err().contains("another executable"));
    assert_eq!(
        b.run(&["instance", "status"]).document()["data"]["pid"],
        pid
    );
}
