//! The instance route, over a real loopback server.
//!
//! Every runtime here is served WITHOUT `PreparedLocalRuntime::start`, which
//! would also start the official refresh and reach Rutgers. The server is the
//! same shared host `start` binds, carrying the same three routes: the local
//! route extension, the local watch route and the presence route.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bcsp_application::{
    ExtensionRequest, LoopbackServer, RequestMethod, RouteExtension, SecondaryWebSocketRoute,
    SessionNonce, WebSocketExtension, spawn_loopback_server_with_sockets,
};
use bcsp_local_runtime::{
    LOCAL_INSTANCE_PATH, LOCAL_PRESENCE_SOCKET_PATH, LocalHeadlessIdleExit,
    LocalInstanceLifecycleV1, LocalInstanceV1, LocalLaunchMode, LocalRouteExtension,
    LocalRuntimePaths, LocalWatchRoute, PersonalSurface, PreparedLocalRuntime,
};
use bcsp_local_user_state::PersonalStateStore;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rbcsp-local-instance-route-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn package(temp: &TestDirectory) -> LocalRuntimePaths {
    let root = temp.path().join("RBCSP package");
    fs::create_dir_all(&root).unwrap();
    let executable = root.join("RBCSP.exe");
    fs::write(&executable, b"test executable").unwrap();
    LocalRuntimePaths::from_executable(executable).unwrap()
}

/// A runtime on a loopback port, served the way `start` serves it minus the
/// official refresh.
struct Served {
    prepared: PreparedLocalRuntime,
    server: LoopbackServer,
    origin: String,
    authority: String,
    nonce: String,
}

impl Served {
    async fn new(prepared: PreparedLocalRuntime) -> Self {
        let extension: Arc<dyn RouteExtension> = prepared.route_extension();
        let watch: Arc<dyn WebSocketExtension> = Arc::new(LocalWatchRoute::new(
            prepared.watch_socket(),
            prepared.desired_watch(),
        ));
        let presence: Arc<dyn WebSocketExtension> = prepared.presence();
        let presence = SecondaryWebSocketRoute::new(LOCAL_PRESENCE_SOCKET_PATH, presence).unwrap();
        let server = spawn_loopback_server_with_sockets(
            extension,
            watch,
            vec![presence],
            prepared.nonce().clone(),
        )
        .await
        .unwrap();
        let origin = server.origin().to_owned();
        let authority = origin.strip_prefix("http://").unwrap().to_owned();
        let nonce = prepared.nonce().as_str().to_owned();
        Self {
            prepared,
            server,
            origin,
            authority,
            nonce,
        }
    }

    /// The instance route's `data`, asked with nothing but the Host header.
    fn instance(&self) -> serde_json::Value {
        let response = get_host_only(&self.authority, LOCAL_INSTANCE_PATH);
        assert_eq!(status(&response), 200, "{response}");
        data(&response)
    }

    /// Asks until `settled` holds. Attaching and detaching are reported by
    /// the server's own tasks after the handshake or the close, so a read
    /// taken at once can legitimately still see the previous state.
    async fn instance_until(
        &self,
        settled: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let instance = self.instance();
            if settled(&instance) {
                return instance;
            }
            assert!(
                Instant::now() < deadline,
                "the instance route never settled: {instance}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn shutdown(self) {
        let Self {
            prepared, server, ..
        } = self;
        server.shutdown().await.unwrap();
        drop(prepared);
    }
}

/// Sends exactly `head` and reads the response to the end; every request here
/// asks the server to close the connection.
fn exchange(authority: &str, head: &str) -> String {
    let mut stream = TcpStream::connect(authority).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(head.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn get_host_only(authority: &str, path: &str) -> String {
    exchange(
        authority,
        &format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"),
    )
}

/// A request carrying everything a state-changing request needs to pass the
/// host's admission, so what answers is the route itself.
fn authenticated(authority: &str, origin: &str, nonce: &str, method: &str, path: &str) -> String {
    exchange(
        authority,
        &format!(
            "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nOrigin: {origin}\r\nx-bcsp-session: {nonce}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    )
}

fn status(response: &str) -> u16 {
    response.split_whitespace().nth(1).unwrap().parse().unwrap()
}

fn body(response: &str) -> &str {
    response.split_once("\r\n\r\n").unwrap().1
}

fn header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    response
        .split_once("\r\n\r\n")
        .unwrap()
        .0
        .lines()
        .skip(1)
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then_some(value.trim())
        })
}

/// The `data` of a local success envelope.
fn data(response: &str) -> serde_json::Value {
    let envelope: serde_json::Value = serde_json::from_str(body(response))
        .unwrap_or_else(|error| panic!("a JSON envelope ({error}): {response}"));
    assert_eq!(envelope["protocolVersion"], 1, "{response}");
    envelope["data"].clone()
}

fn timestamp(value: &serde_json::Value) -> OffsetDateTime {
    let text = value
        .as_str()
        .unwrap_or_else(|| panic!("a timestamp: {value}"));
    // UTC, and said to be UTC.
    assert!(text.ends_with('Z'), "{text}");
    OffsetDateTime::parse(text, &Rfc3339).unwrap()
}

/// Opens a presence socket and HOLDS it. Dropping the stream closes the page.
fn open_presence_socket(authority: &str, origin: &str, nonce: &str) -> TcpStream {
    open_socket(authority, LOCAL_PRESENCE_SOCKET_PATH, origin, nonce)
}

/// Opens a watch socket and HOLDS it, so the caller is a real audience.
fn open_watch_socket(authority: &str, origin: &str, nonce: &str) -> TcpStream {
    open_socket(authority, "/api/v1/watch", origin, nonce)
}

fn open_socket(authority: &str, path: &str, origin: &str, nonce: &str) -> TcpStream {
    let mut stream = TcpStream::connect(authority).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {path}?session={nonce} HTTP/1.1\r\nHost: {authority}\r\nOrigin: {origin}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: bcsp.v1\r\n\r\n"
    )
    .unwrap();
    stream.flush().unwrap();
    let response = read_upgrade_response(&mut stream);
    assert_eq!(status(&response), 101, "{response}");
    stream
}

/// Reads the 101 and nothing after it: the connection stays open, and the
/// host's first heartbeat may share the segment with the headers.
fn read_upgrade_response(stream: &mut TcpStream) -> String {
    let mut response = Vec::new();
    let mut buffer = [0_u8; 2_048];
    loop {
        if let Some(header_end) = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|at| at + 4)
        {
            response.truncate(header_end);
            break;
        }
        let read = stream.read(&mut buffer).unwrap();
        assert!(read > 0, "the response ended before it was complete");
        response.extend_from_slice(&buffer[..read]);
    }
    String::from_utf8(response).unwrap()
}

fn presence_hello(tab: &str) -> String {
    format!(
        "{{\"protocolVersion\":1,\"messageId\":\"00000000-0000-4000-8000-000000000001\",\"payload\":{{\"type\":\"HELLO\",\"tabId\":\"{tab}\"}}}}"
    )
}

/// Writes one masked client text frame.
fn send_websocket_text(stream: &mut TcpStream, text: &str) {
    let payload = text.as_bytes();
    assert!(payload.len() < 65_536, "test frames stay small");
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut frame = vec![0x81u8];
    if payload.len() < 126 {
        frame.push(0x80 | u8::try_from(payload.len()).unwrap());
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (index, byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[index % 4]);
    }
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();
}

/// Reads server frames until one carries text, skipping the transport's
/// pings. Server frames are never masked.
fn read_websocket_text(stream: &mut TcpStream) -> String {
    loop {
        let mut header = [0u8; 2];
        stream.read_exact(&mut header).unwrap();
        let opcode = header[0] & 0x0f;
        let length = match usize::from(header[1] & 0x7f) {
            126 => {
                let mut extended = [0u8; 2];
                stream.read_exact(&mut extended).unwrap();
                usize::from(u16::from_be_bytes(extended))
            }
            127 => panic!("test frames never need 64-bit lengths"),
            value => value,
        };
        let mut payload = vec![0u8; length];
        stream.read_exact(&mut payload).unwrap();
        if opcode == 0x1 {
            return String::from_utf8(payload).unwrap();
        }
        assert_ne!(opcode, 0x8, "the runtime closed the socket");
    }
}

/// Registers one page and waits for the runtime to say it is counted.
fn open_page(served: &Served, tab: &str) -> TcpStream {
    let mut page = open_presence_socket(&served.authority, &served.origin, &served.nonce);
    send_websocket_text(&mut page, &presence_hello(tab));
    let registered = read_websocket_text(&mut page);
    assert!(registered.contains("REGISTERED"), "{registered}");
    page
}

/// Holds a mutex on a helper thread until released.
struct HeldMutex {
    release: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HeldMutex {
    fn hold<T: Send + 'static>(mutex: Arc<Mutex<T>>) -> Self {
        let (held, held_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let guard = mutex.lock().expect("hold the mutex");
            held.send(()).expect("announce the hold");
            let _ = release_rx.recv();
            drop(guard);
        });
        held_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the holder thread acquires the mutex");
        Self {
            release: Some(release),
            thread: Some(thread),
        }
    }

    fn release(mut self) {
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            thread.join().expect("holder thread");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_only_read_reports_the_runtime_and_the_bootstrap_nonce() {
    let temp = TestDirectory::new("fields");
    let before = OffsetDateTime::now_utc() - Duration::from_millis(1);
    let served = Served::new(PreparedLocalRuntime::open(package(&temp)).unwrap()).await;

    let response = get_host_only(&served.authority, LOCAL_INSTANCE_PATH);
    assert_eq!(status(&response), 200, "{response}");
    assert!(
        header(&response, "content-type")
            .is_some_and(|value| value.starts_with("application/json")),
        "{response}"
    );
    assert_eq!(header(&response, "cache-control"), Some("no-store"));
    let instance = data(&response);
    assert_eq!(
        instance
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "contractVersion",
            "idleExit",
            "lifecycle",
            "mode",
            "pages",
            "pid",
            "release",
            "sessionNonce",
            "startedAt",
            "watchConnections",
        ]),
    );
    assert_eq!(instance["contractVersion"], 1);
    assert_eq!(instance["mode"], "BROWSER");
    assert_eq!(instance["lifecycle"], "RUNNING");
    assert_eq!(instance["release"], env!("CARGO_PKG_VERSION"));
    assert_eq!(instance["pid"], std::process::id());
    assert_eq!(instance["pages"], 0);
    assert_eq!(instance["watchConnections"], 0);
    assert!(instance["idleExit"].is_null(), "{instance}");
    let started_at = timestamp(&instance["startedAt"]);
    assert!(started_at >= before, "{started_at} < {before}");
    assert!(started_at <= OffsetDateTime::now_utc());
    assert_eq!(started_at, served.prepared.started_at());

    // The same answer decodes as the published contract type.
    let typed: LocalInstanceV1 = serde_json::from_value(instance.clone()).unwrap();
    assert_eq!(typed.mode, LocalLaunchMode::Browser);
    assert_eq!(typed.lifecycle, LocalInstanceLifecycleV1::Running);
    assert_eq!(typed.idle_exit, None);

    // The bootstrap read, under the same Host-only admission, hands out the
    // same session nonce: the route exposes nothing it did not already.
    let bootstrap = get_host_only(&served.authority, "/api/v1/local/bootstrap");
    assert_eq!(status(&bootstrap), 200, "{bootstrap}");
    assert_eq!(instance["sessionNonce"], data(&bootstrap)["sessionNonce"]);
    assert_eq!(instance["sessionNonce"], served.nonce.as_str());

    served.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_instance_route_keeps_the_local_admission_and_method_boundaries() {
    let temp = TestDirectory::new("boundaries");
    let served = Served::new(PreparedLocalRuntime::open(package(&temp)).unwrap()).await;
    let port = served.authority.rsplit_once(':').unwrap().1.to_owned();

    // The Host must be the exact loopback authority, as for every local route.
    let misdirected = exchange(
        &served.authority,
        &format!(
            "GET {LOCAL_INSTANCE_PATH} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(status(&misdirected), 421, "{misdirected}");

    // The route is a read. Every other method reaches it past admission and
    // is refused by the route, not passed on to the product routes.
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        let refused = authenticated(
            &served.authority,
            &served.origin,
            &served.nonce,
            method,
            LOCAL_INSTANCE_PATH,
        );
        assert_eq!(status(&refused), 405, "{method}: {refused}");
        let error: serde_json::Value = serde_json::from_str(body(&refused)).unwrap();
        assert_eq!(error["error"]["code"], "METHOD_NOT_ALLOWED", "{method}");
    }

    served.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_and_watch_connections_follow_what_is_attached() {
    let temp = TestDirectory::new("attached");
    let served = Served::new(PreparedLocalRuntime::open(package(&temp)).unwrap()).await;

    let page = open_page(&served, "00000000-0000-4000-8000-0000000ab101");
    assert_eq!(served.instance()["pages"], 1);

    let watch = open_watch_socket(&served.authority, &served.origin, &served.nonce);
    let instance = served
        .instance_until(|instance| instance["watchConnections"] == 1)
        .await;
    assert_eq!(instance["pages"], 1);

    drop(watch);
    served
        .instance_until(|instance| instance["watchConnections"] == 0)
        .await;
    drop(page);
    let instance = served
        .instance_until(|instance| instance["pages"] == 0)
        .await;
    // The browser countdown is running, a minute long; it has not exited.
    assert_eq!(instance["lifecycle"], "RUNNING");

    served.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exit_request_turns_the_instance_exiting() {
    let temp = TestDirectory::new("exiting");
    let served = Served::new(PreparedLocalRuntime::open(package(&temp)).unwrap()).await;
    assert_eq!(served.instance()["lifecycle"], "RUNNING");

    let accepted = authenticated(
        &served.authority,
        &served.origin,
        &served.nonce,
        "POST",
        "/api/v1/local/exit",
    );
    assert_eq!(status(&accepted), 204, "{accepted}");
    // Nothing withdraws an exit request; the route keeps saying so for as
    // long as the runtime still answers.
    assert_eq!(served.instance()["lifecycle"], "EXITING");
    assert_eq!(served.instance()["lifecycle"], "EXITING");

    served.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_runtime_reports_its_mode_and_when_it_would_exit() {
    let temp = TestDirectory::new("headless");
    let served = Served::new(
        PreparedLocalRuntime::open_headless(package(&temp), LocalHeadlessIdleExit::default())
            .unwrap(),
    )
    .await;
    let idle = Duration::from_secs(600);

    let asked = OffsetDateTime::now_utc();
    let instance = served.instance();
    let answered = OffsetDateTime::now_utc();
    assert_eq!(instance["mode"], "HEADLESS");
    assert_eq!(instance["lifecycle"], "RUNNING");
    assert_eq!(instance["idleExit"]["afterSeconds"], 600);
    // The question is itself a request, so the idle period runs from it.
    let due_at = timestamp(&instance["idleExit"]["dueAt"]);
    assert!(due_at >= asked + idle - Duration::from_secs(1), "{due_at}");
    assert!(
        due_at <= answered + idle + Duration::from_secs(1),
        "{due_at}"
    );

    // Nothing is due while a page is open.
    let page = open_page(&served, "00000000-0000-4000-8000-0000000ab102");
    let instance = served.instance();
    assert_eq!(instance["pages"], 1);
    assert_eq!(instance["idleExit"]["afterSeconds"], 600);
    assert!(instance["idleExit"]["dueAt"].is_null(), "{instance}");

    drop(page);
    let instance = served
        .instance_until(|instance| instance["pages"] == 0)
        .await;
    assert!(instance["idleExit"]["dueAt"].is_string(), "{instance}");

    // Once an exit is asked for, nothing is due any more.
    let accepted = authenticated(
        &served.authority,
        &served.origin,
        &served.nonce,
        "POST",
        "/api/v1/local/exit",
    );
    assert_eq!(status(&accepted), 204, "{accepted}");
    let instance = served.instance();
    assert_eq!(instance["lifecycle"], "EXITING");
    assert_eq!(instance["idleExit"]["afterSeconds"], 600);
    assert!(instance["idleExit"]["dueAt"].is_null(), "{instance}");

    served.shutdown().await;
}

/// An extension assembled without a runtime -- an isolated fixture -- has no
/// instance to describe, and says so rather than inventing one.
#[test]
fn an_extension_built_without_a_runtime_does_not_invent_an_instance() {
    let temp = TestDirectory::new("no-runtime");
    let prepared = PreparedLocalRuntime::open(package(&temp)).unwrap();
    let surface = PersonalSurface::new(
        prepared.operational().database(),
        PersonalStateStore::open(prepared.paths().database()).unwrap(),
        prepared.watch_socket(),
    );
    let routes = LocalRouteExtension::new(SessionNonce::generate(), Box::new(surface), || {});
    let response = routes.handle(ExtensionRequest::new(
        RequestMethod::Get,
        LOCAL_INSTANCE_PATH,
        None,
        Vec::new(),
    ));
    assert_eq!(response.status(), 500);
    let error: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(error["error"]["code"], "INTERNAL_ERROR");
}

/// The route a client asks before deciding whether to start a second runtime
/// must not queue behind the first one's work. A scoped service status, among
/// others, holds this lock for about a second.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_instance_route_answers_while_the_operational_storage_lock_is_held() {
    let temp = TestDirectory::new("storage-lock");
    let served = Served::new(PreparedLocalRuntime::open(package(&temp)).unwrap()).await;
    let hold = HeldMutex::hold(served.prepared.operational().database());

    let authority = served.authority.clone();
    let instance = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || get_host_only(&authority, LOCAL_INSTANCE_PATH)),
    )
    .await
    .expect("the instance route must not wait for the operational storage lock")
    .unwrap();
    assert_eq!(status(&instance), 200, "{instance}");

    // The bootstrap read does wait for that lock, which is what shows the
    // lock was really held above.
    let authority = served.authority.clone();
    let mut bootstrap =
        tokio::task::spawn_blocking(move || get_host_only(&authority, "/api/v1/local/bootstrap"));
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut bootstrap)
            .await
            .is_err(),
        "the bootstrap read answered while the lock was held"
    );
    hold.release();
    let bootstrap = tokio::time::timeout(Duration::from_secs(10), bootstrap)
        .await
        .expect("the bootstrap read completes once the lock is released")
        .unwrap();
    assert_eq!(status(&bootstrap), 200, "{bootstrap}");

    served.shutdown().await;
}
