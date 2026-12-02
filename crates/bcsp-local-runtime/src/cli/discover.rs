//! Finding the instance of this package, and starting one when allowed.
//!
//! Discovery reads `data\rbcsp.instance.lock` without claiming anything --
//! no data folder is created, no lock is taken, no database is opened -- and
//! then checks the installation digest returned by the instance. A legacy
//! response without a digest can serve compatible reads.

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use bcsp_contracts::is_canonical_session_nonce;
use serde::Serialize;
use time::OffsetDateTime;

use super::http::{Request, Response, exchange, success_data};
use super::launch;
use super::output::{CliError, CliErrorCode, MetaInstance, RELEASE, Warning};
use super::{CliPackage, Progress};
use crate::instance::{LocalInstanceRecord, read_local_instance_record};
use crate::{
    LOCAL_INSTANCE_LOCK_FILE_NAME, LOCAL_INSTANCE_PATH, LocalHeadlessIdleExit,
    LocalInstanceIdleExitV1, LocalInstanceLifecycleV1, LocalInstanceV1, LocalLaunchMode,
    LocalRuntimePaths, LoopbackBrowserUrl,
};

/// How often discovery is repeated while waiting for an instance to start
/// or to finish exiting.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// The longest one discovery request may take. The instance route reads
/// memory only, so an instance that does not answer in this time is not
/// going to; a status check should not spend the whole command on it.
const DISCOVERY_REQUEST_LIMIT: Duration = Duration::from_secs(10);
/// The time a discovery request gets while waiting for an instance to start
/// even when the start timeout is nearly over, so the last look still sees
/// what is there; a live instance answers in milliseconds.
const DISCOVERY_GRACE: Duration = Duration::from_secs(1);
/// How long an exiting instance is given to finish before a new one is
/// started in its place.
const EXITING_WAIT: Duration = Duration::from_secs(15);

/// What starts a headless instance: [`launch::launch`], except in a test.
type Launcher = Box<dyn FnMut(&CliPackage, LocalHeadlessIdleExit, Instant) -> Result<(), CliError>>;

/// Why no usable instance was found, as `lockRecord` reports it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum LockRecordState {
    /// No record: no process owns this package.
    Absent,
    /// A record with nothing in it: an instance is starting, or stopped
    /// before it could write its address.
    Empty,
    /// A record that is not an address an instance writes.
    Invalid,
    /// A record naming an address where no instance of this kind answers.
    Unhealthy,
    ForeignPackage,
}

/// A session nonce. Never written out: its `Debug` says only that there is
/// one, and nothing in the command line's output carries it.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Nonce(String);

impl Nonce {
    pub(crate) fn parse(value: String) -> Option<Self> {
        is_canonical_session_nonce(&value).then_some(Self(value))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Nonce {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Nonce(..)")
    }
}

/// What the instance route reported, without its session.
#[derive(Clone, Debug)]
pub(crate) struct ReportedFacts {
    pub(crate) watch_receipts: bool,
    pub(crate) mode: LocalLaunchMode,
    pub(crate) lifecycle: LocalInstanceLifecycleV1,
    pub(crate) release: String,
    pub(crate) pid: u32,
    pub(crate) started_at: OffsetDateTime,
    pub(crate) pages: u64,
    pub(crate) watch_connections: u64,
    pub(crate) idle_exit: Option<LocalInstanceIdleExitV1>,
}

/// An instance that answered.
#[derive(Clone, Debug)]
pub(crate) struct LiveInstance {
    url: LoopbackBrowserUrl,
    /// `None` for an instance from before the instance route, which answers
    /// `GET /` and nothing more about itself.
    facts: Option<ReportedFacts>,
    nonce: Option<Nonce>,
    verified: bool,
}

impl LiveInstance {
    fn reported(url: LoopbackBrowserUrl, report: LocalInstanceV1, nonce: Nonce) -> Self {
        Self {
            url,
            facts: Some(ReportedFacts {
                watch_receipts: report.watch_receipts,
                mode: report.mode,
                lifecycle: report.lifecycle,
                release: report.release,
                pid: report.pid,
                started_at: report.started_at,
                pages: report.pages,
                watch_connections: report.watch_connections,
                idle_exit: report.idle_exit,
            }),
            nonce: Some(nonce),
            verified: report.package_id.is_some(),
        }
    }

    const fn legacy(url: LoopbackBrowserUrl) -> Self {
        Self {
            url,
            facts: None,
            nonce: None,
            verified: false,
        }
    }

    pub(crate) fn require_verified(&self) -> Result<(), CliError> {
        if self.verified {
            Ok(())
        } else {
            Err(CliError::cli(
                CliErrorCode::PackageUnverified,
                "This instance does not report a verifiable installation ID. Close it from its own console and start this package.",
            ))
        }
    }

    pub(crate) const fn url(&self) -> &LoopbackBrowserUrl {
        &self.url
    }

    pub(crate) const fn port(&self) -> u16 {
        self.url.port()
    }

    pub(crate) fn origin(&self) -> String {
        self.url.as_str().trim_end_matches('/').to_owned()
    }

    pub(crate) const fn facts(&self) -> Option<&ReportedFacts> {
        self.facts.as_ref()
    }

    /// Whether the instance takes requests. One that does not report its
    /// lifecycle answered `GET /`, which is all an older release says.
    pub(crate) fn running(&self) -> bool {
        self.facts
            .as_ref()
            .is_none_or(|facts| facts.lifecycle == LocalInstanceLifecycleV1::Running)
    }

    pub(crate) fn nonce(&self) -> Option<&str> {
        self.nonce.as_ref().map(Nonce::as_str)
    }

    pub(crate) fn set_nonce(&mut self, nonce: Nonce) {
        self.nonce = Some(nonce);
    }

    /// Whether `other` is this same instance: at the same address, the same
    /// process started at the same time. An instance from before the
    /// instance route reports neither, so only its address is compared.
    pub(crate) fn is_same_as(&self, other: &Self) -> bool {
        self.url == other.url
            && self.verified == other.verified
            && match (&self.facts, &other.facts) {
                (Some(mine), Some(theirs)) => {
                    mine.pid == theirs.pid && mine.started_at == theirs.started_at
                }
                (None, None) => true,
                _ => false,
            }
    }

    /// What `instance status` and `instance start` report about it.
    pub(crate) fn report(&self) -> InstanceReport {
        match &self.facts {
            Some(facts) => InstanceReport {
                running: true,
                origin: self.origin(),
                mode: Some(facts.mode),
                lifecycle: facts.lifecycle,
                release: Some(facts.release.clone()),
                pid: Some(facts.pid),
                started_at: Some(facts.started_at),
                pages: Some(facts.pages),
                watch_connections: Some(facts.watch_connections),
                idle_exit: facts.idle_exit,
                unknown_fields: Vec::new(),
            },
            None => InstanceReport {
                running: true,
                origin: self.origin(),
                mode: None,
                lifecycle: LocalInstanceLifecycleV1::Running,
                release: None,
                pid: None,
                started_at: None,
                pages: None,
                watch_connections: None,
                idle_exit: None,
                unknown_fields: vec![
                    "mode",
                    "release",
                    "pid",
                    "startedAt",
                    "pages",
                    "watchConnections",
                    "idleExit",
                ],
            },
        }
    }

    pub(crate) fn meta(&self, launched_by_this_call: bool) -> MetaInstance {
        MetaInstance {
            origin: self.origin(),
            mode: self.facts.as_ref().map(|facts| facts.mode),
            pid: self.facts.as_ref().map(|facts| facts.pid),
            started_at: self.facts.as_ref().map(|facts| facts.started_at),
            launched_by_this_call,
        }
    }

    /// INSTANCE_RELEASE_MISMATCH when the instance is not this release.
    pub(crate) fn warnings(&self) -> Vec<Warning> {
        match &self.facts {
            Some(facts) if self.verified && facts.release == RELEASE => Vec::new(),
            Some(_) if !self.verified => vec![Warning {code:"INSTANCE_RELEASE_MISMATCH",message:"This instance omits its installation ID. Only compatible read operations are available.".into()}],
            Some(facts) => vec![Warning {
                code: "INSTANCE_RELEASE_MISMATCH",
                message: format!(
                    "the instance runs release {}, and this RBCSP.exe is release {RELEASE}",
                    facts.release
                ),
            }],
            None => vec![Warning {
                code: "INSTANCE_RELEASE_MISMATCH",
                message: format!(
                    "the instance does not serve {LOCAL_INSTANCE_PATH}, so it is a release \
                     earlier than this RBCSP.exe ({RELEASE})"
                ),
            }],
        }
    }
}

/// `data` of `instance status` for a running instance.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstanceReport {
    running: bool,
    origin: String,
    mode: Option<LocalLaunchMode>,
    lifecycle: LocalInstanceLifecycleV1,
    release: Option<String>,
    pid: Option<u32>,
    #[serde(with = "time::serde::rfc3339::option")]
    started_at: Option<OffsetDateTime>,
    pages: Option<u64>,
    watch_connections: Option<u64>,
    /// `null` on a browser instance, which has no idle exit.
    idle_exit: Option<LocalInstanceIdleExitV1>,
    /// Fields the instance did not report; their values are `null`.
    unknown_fields: Vec<&'static str>,
}

/// What discovery found.
#[derive(Debug)]
pub(crate) enum Discovery {
    /// An instance answered; it may be exiting.
    Live(LiveInstance),
    NotRunning(LockRecordState),
}

/// How a command may start an instance.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StartPlan {
    /// How long to wait for a started instance to answer.
    pub(crate) timeout: Duration,
    pub(crate) idle_exit: LocalHeadlessIdleExit,
}

/// The package a command acts on, the time it has, and whether it may start
/// an instance. One command starts at most one instance, however often it
/// has to look for one.
pub(crate) struct Reach<'package> {
    package: &'package CliPackage,
    paths: LocalRuntimePaths,
    deadline: Instant,
    start: Option<StartPlan>,
    launched: bool,
    launcher: Launcher,
}

impl<'package> Reach<'package> {
    pub(crate) fn new(
        package: &'package CliPackage,
        deadline: Instant,
        start: Option<StartPlan>,
    ) -> Result<Self, CliError> {
        Ok(Self {
            package,
            paths: package.paths()?,
            deadline,
            start,
            launched: false,
            launcher: Box::new(launch::launch),
        })
    }

    /// The same reach with `launcher` in place of starting a real instance.
    #[cfg(test)]
    pub(crate) fn with_launcher(
        mut self,
        launcher: impl FnMut(&CliPackage, LocalHeadlessIdleExit, Instant) -> Result<(), CliError>
        + 'static,
    ) -> Self {
        self.launcher = Box::new(launcher);
        self
    }

    pub(crate) const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Whether this command launched an instance.
    pub(crate) const fn launched(&self) -> bool {
        self.launched
    }

    /// Reads the record and asks the instance it names, once.
    pub(crate) fn discover(&self) -> Result<Discovery, CliError> {
        self.discover_until(self.deadline)
    }

    /// [`Self::discover`], with the request to the instance ending by
    /// `until` as well as by the command's deadline.
    fn discover_until(&self, until: Instant) -> Result<Discovery, CliError> {
        match read_local_instance_record(&self.paths) {
            LocalInstanceRecord::Absent => Ok(Discovery::NotRunning(LockRecordState::Absent)),
            LocalInstanceRecord::Empty => Ok(Discovery::NotRunning(LockRecordState::Empty)),
            LocalInstanceRecord::Invalid => Ok(Discovery::NotRunning(LockRecordState::Invalid)),
            LocalInstanceRecord::Published(url) => {
                ask(url, &self.paths.package_id(), until.min(self.deadline))
            }
        }
    }

    /// A running instance: the one there is, or -- when the command may
    /// start one -- one it starts and waits for.
    ///
    /// An exiting instance is given up to 15 seconds to finish before a new
    /// one is started. A launch is made only before the start timeout has
    /// passed, and only once: several commands starting at once each launch
    /// one process, the package's single-instance lock keeps one of them,
    /// and the others exit. Every request made while waiting ends with the
    /// start timeout, give or take [`DISCOVERY_GRACE`].
    pub(crate) fn running_instance(
        &mut self,
        progress: &mut Progress<'_>,
    ) -> Result<LiveInstance, CliError> {
        let begin = Instant::now();
        let start_deadline = self.start.map_or(self.deadline, |plan| {
            (begin + plan.timeout).min(self.deadline)
        });
        let mut waited_for_exit = false;
        // What was found last, for the timeout's details: the record, or
        // `None` for an instance that answered and was exiting. Set by every
        // branch that goes on to the timeout check below.
        let mut last: Option<LockRecordState>;
        loop {
            progress.check_cancelled()?;
            match self.discover_until(start_deadline.max(Instant::now() + DISCOVERY_GRACE))? {
                Discovery::Live(instance) if instance.running() => {
                    if self.launched {
                        progress.note(format_args!(
                            "the instance answered at {} after {} ms",
                            instance.origin(),
                            begin.elapsed().as_millis()
                        ));
                    }
                    return Ok(instance);
                }
                Discovery::Live(instance) => {
                    if self.start.is_none() {
                        return Err(CliError::cli(
                            CliErrorCode::InstanceNotRunning,
                            "the instance is exiting and --no-start was given",
                        )
                        .with_detail(exiting_detail()));
                    }
                    last = None;
                    if !waited_for_exit {
                        waited_for_exit = true;
                        progress.note(format_args!(
                            "the instance at {} is exiting; waiting for it to finish",
                            instance.origin()
                        ));
                        let until = (Instant::now() + EXITING_WAIT).min(start_deadline);
                        while Instant::now() < until {
                            progress.check_cancelled()?;
                            if self.wait_until_released(
                                instance.url(),
                                until.min(Instant::now() + POLL_INTERVAL),
                            ) {
                                break;
                            }
                        }
                        continue;
                    }
                }
                Discovery::NotRunning(state) => {
                    last = Some(state);
                    let Some(plan) = self.start else {
                        return Err(CliError::cli(
                            CliErrorCode::InstanceNotRunning,
                            "no instance is running and --no-start was given",
                        )
                        .with_detail(self.lock_record_detail(state)));
                    };
                    // Not once the start timeout has passed: the instance
                    // would start with no one waiting for it.
                    if !self.launched && Instant::now() < start_deadline {
                        self.launched = true;
                        progress.note(format_args!(
                            "no instance is running ({state:?}); starting a headless instance"
                        ));
                        // The launcher is waited for until the command's
                        // deadline, not the start timeout's: one left
                        // running would outlast the command.
                        progress.check_cancelled()?;
                        (self.launcher)(self.package, plan.idle_exit, self.deadline)?;
                        continue;
                    }
                }
            }
            let now = Instant::now();
            if now >= start_deadline {
                return Err(self.start_timeout(now.duration_since(begin), last));
            }
            progress.sleep(POLL_INTERVAL.min(start_deadline - now))?;
        }
    }

    /// INSTANCE_START_TIMEOUT after `waited`, with what was found last and
    /// whether this command launched an instance, which may still be
    /// starting.
    fn start_timeout(&self, waited: Duration, last: Option<LockRecordState>) -> CliError {
        CliError::cli(
            CliErrorCode::InstanceStartTimeout,
            format!("no instance answered within {} ms", waited.as_millis()),
        )
        .with_detail(last.map_or_else(exiting_detail, |state| self.lock_record_detail(state)))
        .with_data(serde_json::json!({ "launchedByThisCall": self.launched }))
        .with_retry_after(5)
    }

    pub(crate) fn disable_launch(&mut self) {
        self.start = None;
    }

    pub(crate) fn set_deadline(&mut self, until: Instant) {
        self.deadline = until;
    }

    /// The instance again, after a request to it failed in a way that says
    /// it may have changed: restarted with a new session, or gone.
    pub(crate) fn find_again(
        &mut self,
        progress: &mut Progress<'_>,
    ) -> Result<LiveInstance, CliError> {
        match self.discover()? {
            Discovery::Live(instance) if instance.running() => Ok(instance),
            _ if self.start.is_some() && !self.launched => self.running_instance(progress),
            Discovery::Live(_) => Err(CliError::cli(
                CliErrorCode::InstanceExited,
                "the instance began to exit while the command ran",
            )),
            Discovery::NotRunning(state) => Err(CliError::cli(
                CliErrorCode::InstanceExited,
                "the instance exited while the command ran",
            )
            .with_detail(self.lock_record_detail(state))),
        }
    }

    /// Waits until the record no longer names `url`: removed, or taken over
    /// by another instance. `false` when `until` passes first.
    pub(crate) fn wait_until_released(&self, url: &LoopbackBrowserUrl, until: Instant) -> bool {
        loop {
            match read_local_instance_record(&self.paths) {
                LocalInstanceRecord::Published(current) if current == *url => {}
                // Removed, or a different instance's: the one at `url` has
                // let the package go. An instance being stopped removes its
                // record and never empties it, so an empty or unfinished
                // record is a new instance starting.
                _ => return true,
            }
            let now = Instant::now();
            if now >= until {
                return false;
            }
            thread::sleep(POLL_INTERVAL.min(until - now));
        }
    }

    /// `{"kind": "LOCK_RECORD", "state", "path"}`. The path lets a caller find
    /// a record left behind by a process that ended abnormally. On Windows
    /// the next instance takes such a record over; elsewhere it keeps every
    /// new instance from starting, and the command line never removes it.
    pub(crate) fn lock_record_detail(&self, state: LockRecordState) -> serde_json::Value {
        serde_json::json!({
            "kind": "LOCK_RECORD",
            "state": state,
            "path": self
                .package
                .root()
                .map(|root| {
                    root.join(crate::LOCAL_DATA_DIRECTORY_NAME)
                        .join(LOCAL_INSTANCE_LOCK_FILE_NAME)
                        .display()
                        .to_string()
                })
                .unwrap_or_default(),
        })
    }
}

/// `{"kind": "LIFECYCLE", "lifecycle": "EXITING"}`: an instance answered,
/// and it was on its way out.
fn exiting_detail() -> serde_json::Value {
    serde_json::json!({
        "kind": "LIFECYCLE",
        "lifecycle": LocalInstanceLifecycleV1::Exiting,
    })
}

/// Asks the instance at `url` about itself, until `deadline` at the latest.
pub(crate) fn ask(
    url: LoopbackBrowserUrl,
    package_id: &str,
    deadline: Instant,
) -> Result<Discovery, CliError> {
    let until = deadline.min(Instant::now() + DISCOVERY_REQUEST_LIMIT);
    let response = match exchange(url.port(), &Request::get(LOCAL_INSTANCE_PATH), None, until) {
        Ok(response) => response,
        Err(super::http::TransportError::Malformed(_) | super::http::TransportError::TooLarge) => {
            return Err(CliError::cli(
                CliErrorCode::ResponseMalformed,
                "The instance discovery response is malformed.",
            ));
        }
        Err(_) => return Ok(Discovery::NotRunning(LockRecordState::Unhealthy)),
    };
    match response.status {
        200 => match reported_instance(url, &response, package_id) {
            Ok(Some(instance)) => Ok(Discovery::Live(instance)),
            Ok(None) => Ok(Discovery::NotRunning(LockRecordState::ForeignPackage)),
            // Not the RBCSP host: the record outlived its instance, and some
            // other program answers on the port now. No instance is there.
            Err(_) if !served_by_rbcsp_host(&response) => {
                Ok(Discovery::NotRunning(LockRecordState::Unhealthy))
            }
            // The RBCSP host, in a form this release cannot read: an
            // instance of another release, which RESPONSE_MALFORMED's hint
            // tells the caller to stop.
            Err(error) => Err(error),
        },
        // An instance from before the instance route: the route falls
        // through to its product routes, which answer a plain 404 with the
        // headers every answer of the RBCSP host carries. It is healthy if
        // it serves its page.
        404 if served_by_rbcsp_host(&response)
            && exchange(url.port(), &Request::get("/"), None, until)
                .is_ok_and(|r| r.status == 200) =>
        {
            Ok(Discovery::Live(LiveInstance::legacy(url)))
        }
        _ if response.status >= 400
            && response.status != 404
            && served_by_rbcsp_host(&response) =>
        {
            Err(super::http::server_error(LOCAL_INSTANCE_PATH, &response))
        }
        _ => Ok(Discovery::NotRunning(LockRecordState::Unhealthy)),
    }
}

/// The instance an answer of the instance route describes.
fn reported_instance(
    url: LoopbackBrowserUrl,
    response: &Response,
    expected: &str,
) -> Result<Option<LiveInstance>, CliError> {
    let mut report: LocalInstanceV1 = success_data(LOCAL_INSTANCE_PATH, response)?;
    if report
        .package_id
        .as_deref()
        .is_some_and(|id| id != expected)
    {
        return Ok(None);
    }
    let nonce = Nonce::parse(std::mem::take(&mut report.session_nonce)).ok_or_else(|| {
        CliError::cli(
            CliErrorCode::ResponseMalformed,
            "the instance reported a session that is not a random UUID",
        )
        .with_http_status(response.status)
    })?;
    Ok(Some(LiveInstance::reported(url, report, nonce)))
}

/// Whether an answer carries the headers the RBCSP host puts on every
/// answer, so a different server that took over the port is not mistaken
/// for an instance.
fn served_by_rbcsp_host(response: &Response) -> bool {
    response.header("x-frame-options") == Some("DENY")
        && response.header("x-content-type-options") == Some("nosniff")
        && response.header("cache-control") == Some("no-store")
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::cli::output::ExitStatus;

    /// A package with an executable file in it and nothing else.
    fn package() -> (tempfile::TempDir, CliPackage) {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("RBCSP.exe");
        std::fs::write(&executable, b"test executable").unwrap();
        (temp, CliPackage::from_executable(executable))
    }

    fn write_record(temp: &tempfile::TempDir, content: &str) {
        let data = temp.path().join(crate::LOCAL_DATA_DIRECTORY_NAME);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join(LOCAL_INSTANCE_LOCK_FILE_NAME), content).unwrap();
    }

    fn quiet(sink: &mut Vec<u8>) -> Progress<'_> {
        Progress {
            stdout: None,
            cancel: None,
            stderr: sink,
            verbose: false,
        }
    }

    /// A port nothing listens on any more.
    fn dead_port() -> u16 {
        TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// A loopback server that answers every connection with its answer, or
    /// with none accepts each one and never says anything. Stops when
    /// dropped.
    struct Scripted {
        port: u16,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Scripted {
        fn new(answer: Option<Vec<u8>>) -> Self {
            let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let stopping = stop.clone();
            let thread = thread::spawn(move || {
                let mut held: Vec<TcpStream> = Vec::new();
                while !stopping.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            match &answer {
                                Some(bytes) => {
                                    stream
                                        .set_read_timeout(Some(Duration::from_secs(5)))
                                        .unwrap();
                                    let mut head = Vec::new();
                                    let mut byte = [0_u8; 1];
                                    while !head.ends_with(b"\r\n\r\n") {
                                        match stream.read(&mut byte) {
                                            Ok(1) => head.push(byte[0]),
                                            _ => break,
                                        }
                                    }
                                    let _ = stream.write_all(bytes);
                                    let _ = stream.flush();
                                }
                                None => held.push(stream),
                            }
                        }
                        Err(_) => thread::sleep(Duration::from_millis(10)),
                    }
                }
            });
            Self {
                port,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for Scripted {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn answer(rbcsp_host: bool, body: &str) -> Vec<u8> {
        let host_headers = if rbcsp_host {
            "cache-control: no-store\r\nx-content-type-options: nosniff\r\nx-frame-options: DENY\r\n"
        } else {
            ""
        };
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n{host_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn instance_body(nonce: &str) -> String {
        format!(
            r#"{{"protocolVersion":1,"data":{{"contractVersion":1,"mode":"HEADLESS","lifecycle":"RUNNING","release":"{RELEASE}","pid":4242,"startedAt":"2026-11-20T00:00:00Z","sessionNonce":"{nonce}","pages":0,"watchConnections":0,"idleExit":null}}}}"#
        )
    }

    /// A launcher that starts nothing and remembers the deadline of every
    /// call.
    fn recording(
        calls: &Arc<Mutex<Vec<Instant>>>,
    ) -> impl FnMut(&CliPackage, LocalHeadlessIdleExit, Instant) -> Result<(), CliError> + 'static
    {
        let calls = calls.clone();
        move |_, _, deadline| {
            calls.lock().unwrap().push(deadline);
            Ok(())
        }
    }

    fn plan(timeout: Duration) -> Option<StartPlan> {
        Some(StartPlan {
            timeout,
            idle_exit: LocalHeadlessIdleExit::default(),
        })
    }

    #[test]
    fn nothing_is_launched_once_the_start_timeout_has_passed() {
        let (_temp, package) = package();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut reach = Reach::new(
            &package,
            Instant::now() + Duration::from_secs(5),
            plan(Duration::ZERO),
        )
        .unwrap()
        .with_launcher(recording(&calls));
        let mut sink = Vec::new();
        let error = reach
            .running_instance(&mut quiet(&mut sink))
            .expect_err("no time to start anything");
        assert_eq!(error.code_name(), "INSTANCE_START_TIMEOUT");
        assert!(calls.lock().unwrap().is_empty(), "nothing was launched");
        assert!(!reach.launched());
        assert_eq!(
            error.data(),
            Some(&serde_json::json!({ "launchedByThisCall": false }))
        );
        assert_eq!(error.details()[0]["state"], "ABSENT");
    }

    #[test]
    fn one_launch_is_made_and_waited_for_until_the_command_deadline() {
        let (temp, package) = package();
        write_record(&temp, &format!("http://127.0.0.1:{}/\n", dead_port()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let deadline = Instant::now() + Duration::from_secs(30);
        // Long enough for the first look: on Windows a connection to a port
        // nobody listens on is refused only after the connect timeout.
        let mut reach = Reach::new(&package, deadline, plan(Duration::from_secs(2)))
            .unwrap()
            .with_launcher(recording(&calls));
        let started = Instant::now();
        let mut sink = Vec::new();
        let error = reach
            .running_instance(&mut quiet(&mut sink))
            .expect_err("nothing ever answers");
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(error.code_name(), "INSTANCE_START_TIMEOUT");
        assert_eq!(error.exit(), ExitStatus::InstanceUnavailable);
        assert!(error.retryable());
        assert_eq!(error.details()[0]["state"], "UNHEALTHY");
        assert_eq!(
            error.data(),
            Some(&serde_json::json!({ "launchedByThisCall": true }))
        );
        // One launch, given until the end of the command rather than the
        // end of the start timeout to hand the instance over.
        assert_eq!(*calls.lock().unwrap(), vec![deadline]);
        assert!(reach.launched());
    }

    #[test]
    fn an_instance_that_never_answers_holds_the_start_only_until_its_timeout() {
        let silent = Scripted::new(None);
        let (temp, package) = package();
        write_record(&temp, &format!("http://127.0.0.1:{}/\n", silent.port));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut reach = Reach::new(
            &package,
            Instant::now() + Duration::from_secs(30),
            plan(Duration::from_millis(300)),
        )
        .unwrap()
        .with_launcher(recording(&calls));
        let started = Instant::now();
        let mut sink = Vec::new();
        let error = reach
            .running_instance(&mut quiet(&mut sink))
            .expect_err("nothing answers");
        // The request gives up with the start timeout and its grace, not
        // after the ten seconds one discovery may otherwise take.
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(error.code_name(), "INSTANCE_START_TIMEOUT");
        assert_eq!(error.details()[0]["state"], "UNHEALTHY");
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn another_program_answering_at_the_recorded_address_is_no_instance() {
        let (temp, package) = package();
        let reach = Reach::new(&package, Instant::now() + Duration::from_secs(10), None).unwrap();
        for body in ["<!doctype html><title>other</title>", "{}"] {
            let other = Scripted::new(Some(answer(false, body)));
            write_record(&temp, &format!("http://127.0.0.1:{}/\n", other.port));
            match reach.discover().unwrap() {
                Discovery::NotRunning(state) => assert_eq!(state, LockRecordState::Unhealthy),
                Discovery::Live(instance) => panic!("{body}: {instance:?}"),
            }
        }
        // A session that is not a random UUID, from something that is not
        // the RBCSP host, is no instance either.
        let other = Scripted::new(Some(answer(false, &instance_body("not-a-uuid"))));
        write_record(&temp, &format!("http://127.0.0.1:{}/\n", other.port));
        assert!(matches!(
            reach.discover().unwrap(),
            Discovery::NotRunning(LockRecordState::Unhealthy)
        ));
    }

    #[test]
    fn the_rbcsp_host_answering_in_another_form_is_response_malformed() {
        let (temp, package) = package();
        let reach = Reach::new(&package, Instant::now() + Duration::from_secs(10), None).unwrap();
        for body in ["{}".to_owned(), instance_body("not-a-uuid")] {
            let host = Scripted::new(Some(answer(true, &body)));
            write_record(&temp, &format!("http://127.0.0.1:{}/\n", host.port));
            let error = reach
                .discover()
                .expect_err("an instance this release cannot read");
            assert_eq!(error.code_name(), "RESPONSE_MALFORMED", "{body}");
            assert_eq!(error.exit(), ExitStatus::Internal);
            assert_eq!(error.http_status(), Some(200));
        }
        // And the form this release reads is an instance.
        let host = Scripted::new(Some(answer(
            true,
            &instance_body("00000000-0000-4000-8000-0000000000aa"),
        )));
        write_record(&temp, &format!("http://127.0.0.1:{}/\n", host.port));
        assert!(matches!(reach.discover().unwrap(), Discovery::Live(_)));
    }

    #[test]
    fn the_same_instance_is_the_same_process_started_at_the_same_time() {
        let url = LoopbackBrowserUrl::parse("http://127.0.0.1:49152/").unwrap();
        let nonce = || Nonce::parse("00000000-0000-4000-8000-0000000000aa".to_owned()).unwrap();
        let report = |pid: u32, started_at: &str| LocalInstanceV1 {
            watch_receipts: true,
            package_id: None,
            contract_version: 1,
            mode: LocalLaunchMode::Headless,
            lifecycle: LocalInstanceLifecycleV1::Running,
            release: RELEASE.to_owned(),
            pid,
            started_at: OffsetDateTime::parse(
                started_at,
                &time::format_description::well_known::Rfc3339,
            )
            .unwrap(),
            session_nonce: String::new(),
            pages: 0,
            watch_connections: 0,
            idle_exit: None,
        };
        let first = LiveInstance::reported(url.clone(), report(1, "2026-11-20T00:00:00Z"), nonce());
        let again = LiveInstance::reported(url.clone(), report(1, "2026-11-20T00:00:00Z"), nonce());
        let restarted =
            LiveInstance::reported(url.clone(), report(1, "2026-11-20T00:00:01Z"), nonce());
        let other = LiveInstance::reported(url.clone(), report(2, "2026-11-20T00:00:00Z"), nonce());
        let elsewhere = LiveInstance::reported(
            LoopbackBrowserUrl::parse("http://127.0.0.1:49153/").unwrap(),
            report(1, "2026-11-20T00:00:00Z"),
            nonce(),
        );
        assert!(first.is_same_as(&again));
        assert!(!first.is_same_as(&restarted));
        assert!(!first.is_same_as(&other));
        assert!(!first.is_same_as(&elsewhere));
        // An older instance reports nothing to compare but its address.
        let legacy = LiveInstance::legacy(url.clone());
        assert!(legacy.is_same_as(&LiveInstance::legacy(url)));
        assert!(!legacy.is_same_as(&first) && !first.is_same_as(&legacy));
    }

    #[test]
    fn without_permission_to_start_a_missing_instance_is_instance_not_running() {
        let (temp, package) = package();
        let mut reach =
            Reach::new(&package, Instant::now() + Duration::from_secs(5), None).unwrap();
        let mut sink = Vec::new();
        let mut progress = Progress {
            stdout: None,
            cancel: None,
            stderr: &mut sink,
            verbose: false,
        };
        let error = reach
            .running_instance(&mut progress)
            .expect_err("nothing runs");
        assert_eq!(error.code_name(), "INSTANCE_NOT_RUNNING");
        assert_eq!(error.exit(), ExitStatus::InstanceUnavailable);
        assert_eq!(error.details()[0]["kind"], "LOCK_RECORD");
        assert_eq!(error.details()[0]["state"], "ABSENT");
        assert!(!reach.launched());
        assert!(
            !temp.path().join(crate::LOCAL_DATA_DIRECTORY_NAME).exists(),
            "looking created nothing"
        );
    }

    #[test]
    fn a_record_is_released_once_it_names_another_address_or_is_gone() {
        let (temp, package) = package();
        let reach = Reach::new(&package, Instant::now() + Duration::from_secs(5), None).unwrap();
        let url = LoopbackBrowserUrl::parse("http://127.0.0.1:49152/").unwrap();
        write_record(&temp, "http://127.0.0.1:49152/\n");
        let started = Instant::now();
        assert!(!reach.wait_until_released(&url, Instant::now() + Duration::from_millis(300)));
        assert!(started.elapsed() >= Duration::from_millis(300));
        for taken_over in ["http://127.0.0.1:49153/\n", ""] {
            write_record(&temp, taken_over);
            assert!(reach.wait_until_released(&url, Instant::now() + Duration::from_secs(5)));
        }
        std::fs::remove_file(
            temp.path()
                .join(crate::LOCAL_DATA_DIRECTORY_NAME)
                .join(LOCAL_INSTANCE_LOCK_FILE_NAME),
        )
        .unwrap();
        assert!(reach.wait_until_released(&url, Instant::now() + Duration::from_secs(5)));
    }

    #[test]
    fn a_nonce_is_never_shown() {
        let nonce = Nonce::parse("00000000-0000-4000-8000-0000000000aa".to_owned()).unwrap();
        assert_eq!(format!("{nonce:?}"), "Nonce(..)");
        let instance = LiveInstance {
            verified: false,
            url: LoopbackBrowserUrl::parse("http://127.0.0.1:49152/").unwrap(),
            facts: None,
            nonce: Some(nonce),
        };
        assert!(!format!("{instance:?}").contains("0000000000aa"));
        assert!(
            !serde_json::to_string(&instance.report())
                .unwrap()
                .contains("0000000000aa")
        );
        assert!(Nonce::parse("not-a-uuid".to_owned()).is_none());
        // Version 1, not random: refused.
        assert!(Nonce::parse("00000000-0000-1000-8000-0000000000aa".to_owned()).is_none());
    }

    #[test]
    fn an_older_instance_is_reported_with_its_unknown_fields() {
        let instance =
            LiveInstance::legacy(LoopbackBrowserUrl::parse("http://127.0.0.1:49152/").unwrap());
        assert!(instance.running());
        let report = serde_json::to_value(instance.report()).unwrap();
        assert_eq!(report["running"], true);
        assert_eq!(report["origin"], "http://127.0.0.1:49152");
        assert!(report["mode"].is_null() && report["pid"].is_null());
        assert_eq!(report["unknownFields"].as_array().unwrap().len(), 7);
        assert_eq!(instance.warnings()[0].code, "INSTANCE_RELEASE_MISMATCH");
    }
}
