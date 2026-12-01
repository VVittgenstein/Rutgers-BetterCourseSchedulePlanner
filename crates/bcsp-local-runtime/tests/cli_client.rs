//! The command line in this process, through `run_cli_with`.
//!
//! The text of `help` and the document of `describe` are compared with the
//! files under `tests/golden/cli/`; set `BCSP_CLI_GOLDEN_UPDATE=1` to write
//! them again after a deliberate change, and read the difference. The
//! release is written there as `<release>`, so a new version number changes
//! no golden; the tests check the release itself separately.
//!
//! The instance and query commands run against a runtime served on loopback
//! WITHOUT `PreparedLocalRuntime::start`, which would also start the
//! official refresh and reach Rutgers. The server is the shared host `start`
//! binds, with the same three routes, and the test publishes its address the
//! way the runtime does. Every query is given `--no-start`. The course data a
//! query reads is seeded locally, in a first lifetime of the package's
//! runtime, as `tests/support` writes it.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bcsp_application::{
    LoopbackServer, PRODUCT_COURSE_DETAIL_PATH, PRODUCT_COURSE_SEARCH_PATH,
    PRODUCT_SECTION_DETAIL_PATH, PRODUCT_SECTION_SEARCH_PATH, RouteExtension,
    SecondaryWebSocketRoute, WebSocketExtension, spawn_loopback_server_with_sockets,
};
use bcsp_contracts::{
    ApiErrorCode, CampusCode, CourseDetailRequestV1, CourseGroupKey, CourseQueryRequestV1,
    CourseSortFieldV1, CourseSortV1, FilterRequestV1, FilterValuesInputV1, HttpRequestEnvelope,
    NormalizedFilterValuesV1, PageRequestV1, SectionDetailRequestV1, SectionKey,
    SectionQueryRequestV1, SectionSortFieldV1, SectionSortV1, SortDirectionV1, TermId,
};
use bcsp_domain::{RutgersTermWindow, RutgersTermWindowScope};
use bcsp_local_runtime::{
    CliPackage, LOCAL_INSTANCE_PATH, LOCAL_PRESENCE_SOCKET_PATH, LocalApiErrorCode,
    LocalInstanceClaim, LocalRuntimePaths, LocalWatchRoute, PreparedLocalRuntime,
    PrimaryInstanceLease, run_cli_with,
};
use serde_json::json;
use time::OffsetDateTime;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rbcsp-cli-client-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// An unpacked package: an executable file and nothing else.
struct Package {
    _directory: TestDirectory,
    executable: PathBuf,
    paths: LocalRuntimePaths,
}

impl Package {
    fn new(label: &str) -> Self {
        let directory = TestDirectory::new(label);
        let root = directory.0.join("RBCSP package");
        fs::create_dir_all(&root).unwrap();
        let executable = root.join("RBCSP.exe");
        fs::write(&executable, b"test executable").unwrap();
        let paths = LocalRuntimePaths::from_executable(&executable).unwrap();
        Self {
            _directory: directory,
            executable,
            paths,
        }
    }

    fn cli(&self) -> CliPackage {
        CliPackage::from_executable(&self.executable)
    }

    fn lock_path(&self) -> PathBuf {
        self.paths
            .data_directory()
            .join(bcsp_local_runtime::LOCAL_INSTANCE_LOCK_FILE_NAME)
    }
}

/// What one command wrote, and its exit code.
struct Ran {
    exit: u8,
    stdout: String,
    stderr: String,
}

impl Ran {
    /// The one JSON document on stdout.
    fn document(&self) -> serde_json::Value {
        assert!(self.stdout.ends_with('\n'), "{}", self.stdout);
        assert_eq!(
            self.stdout.matches('\n').count(),
            1,
            "compact output is one line: {}",
            self.stdout
        );
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|error| panic!("{error}: {}", self.stdout))
    }
}

fn run(package: &CliPackage, line: &[&str]) -> Ran {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit = run_cli_with(
        line.iter().map(OsString::from).collect(),
        package,
        &mut stdout,
        &mut stderr,
    );
    Ran {
        exit,
        stdout: String::from_utf8(stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(stderr).expect("stderr is UTF-8"),
    }
}

/// `run` on a blocking thread, for a test whose runtime serves the instance.
async fn run_blocking(package: &CliPackage, line: &[&str]) -> Ran {
    let package = package.clone();
    let line: Vec<String> = line.iter().map(|word| (*word).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let words: Vec<&str> = line.iter().map(String::as_str).collect();
        run(&package, &words)
    })
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// Goldens
// ---------------------------------------------------------------------------

fn golden_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join("cli")
        .join(name)
}

/// Compares `actual` with the golden file byte for byte. The file is read
/// with any CRLF a Windows checkout gave it turned back into LF, which is
/// what the command line writes.
fn assert_golden(name: &str, actual: &str) {
    let path = golden_path(name);
    if std::env::var_os("BCSP_CLI_GOLDEN_UPDATE").is_some_and(|value| value == "1") {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .replace("\r\n", "\n");
    if expected != actual {
        let line = expected
            .lines()
            .zip(actual.lines())
            .position(|(left, right)| left != right)
            .map_or_else(
                || "the line counts differ".to_owned(),
                |index| format!("first difference at line {}", index + 1),
            );
        panic!(
            "{name} differs from its golden ({line}); set BCSP_CLI_GOLDEN_UPDATE=1 to rewrite \
             it\n--- actual ---\n{actual}"
        );
    }
}

/// `text` with the release replaced by `<release>`, after checking it occurs
/// `expected` times: the places it is meant to be, and no others.
fn mask_release(text: &str, expected: usize) -> String {
    let release = env!("CARGO_PKG_VERSION");
    assert_eq!(
        text.matches(release).count(),
        expected,
        "release {release} in:\n{text}"
    );
    text.replace(release, "<release>")
}

/// The help topics with a golden each: the overview, every command, and
/// every noun.
const HELP_TOPICS: &[(&str, &[&str])] = &[
    ("help.txt", &[]),
    ("help-help.txt", &["help"]),
    ("help-describe.txt", &["describe"]),
    ("help-version.txt", &["version"]),
    ("help-instance.txt", &["instance"]),
    ("help-instance-status.txt", &["instance", "status"]),
    ("help-instance-start.txt", &["instance", "start"]),
    ("help-instance-stop.txt", &["instance", "stop"]),
    ("help-serve.txt", &["serve"]),
    ("help-service.txt", &["service"]),
    ("help-service-status.txt", &["service", "status"]),
    ("help-catalog.txt", &["catalog"]),
    ("help-catalog-subjects.txt", &["catalog", "subjects"]),
    ("help-catalog-core-codes.txt", &["catalog", "core-codes"]),
    ("help-filters.txt", &["filters"]),
    ("help-filters-options.txt", &["filters", "options"]),
    ("help-courses.txt", &["courses"]),
    ("help-courses-search.txt", &["courses", "search"]),
    ("help-courses-show.txt", &["courses", "show"]),
    ("help-sections.txt", &["sections"]),
    ("help-sections-search.txt", &["sections", "search"]),
    ("help-sections-show.txt", &["sections", "show"]),
    ("help-open.txt", &["open"]),
    ("help-open-status.txt", &["open", "status"]),
];

/// How often the release appears in the text of a help topic: once in the
/// overview, nowhere else.
fn releases_in(name: &str) -> usize {
    usize::from(name == "help.txt")
}

#[test]
fn help_text_matches_its_golden() {
    let package = Package::new("help");
    for (name, topic) in HELP_TOPICS {
        let mut line = vec!["help"];
        line.extend_from_slice(topic);
        let ran = run(&package.cli(), &line);
        assert_eq!(ran.exit, 0, "{line:?}: {}", ran.stdout);
        assert!(ran.stderr.is_empty(), "{line:?}: {}", ran.stderr);
        assert!(ran.stdout.is_ascii(), "{line:?}");
        assert!(!ran.stdout.contains('\r'), "{line:?}");
        assert_golden(name, &mask_release(&ran.stdout, releases_in(name)));
    }
    let overview = run(&package.cli(), &["help"]).stdout;
    assert!(overview.contains(&format!(
        "RBCSP command line, release {}, CLI contract 1.",
        env!("CARGO_PKG_VERSION")
    )));
    // -h and --help after a command are the same text.
    for (line, name) in [
        (
            &["instance", "start", "--help"][..],
            "help-instance-start.txt",
        ),
        (&["serve", "-h"][..], "help-serve.txt"),
        (&["-h"][..], "help.txt"),
        (&["--help"][..], "help.txt"),
    ] {
        let ran = run(&package.cli(), line);
        assert_eq!(ran.exit, 0);
        assert_golden(name, &mask_release(&ran.stdout, releases_in(name)));
    }
    assert!(
        !package.paths.data_directory().exists(),
        "help starts nothing"
    );
}

#[test]
fn describe_matches_its_golden() {
    let package = Package::new("describe");
    let ran = run(&package.cli(), &["describe", "--pretty"]);
    assert_eq!(ran.exit, 0, "{}", ran.stdout);
    assert!(ran.stderr.is_empty());
    let document: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(document["data"]["release"], env!("CARGO_PKG_VERSION"));
    assert_eq!(document["meta"]["release"], env!("CARGO_PKG_VERSION"));
    // The one value that changes from call to call, and the release, which
    // changes from version to version.
    let masked: String = mask_release(&ran.stdout, 2)
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("\"evaluatedAt\": ") {
                let indent = &line[..line.len() - line.trim_start().len()];
                format!("{indent}\"evaluatedAt\": \"<evaluatedAt>\",\n")
            } else {
                format!("{line}\n")
            }
        })
        .collect();
    assert_golden("describe.json", &masked);
    assert!(
        !package.paths.data_directory().exists(),
        "describe starts nothing"
    );
}

#[test]
fn describe_lists_every_command_help_lists_and_every_error_code() {
    let package = Package::new("describe-codes");
    let describe = run(&package.cli(), &["describe"]).document();
    assert_eq!(describe["ok"], true);
    let data = &describe["data"];
    assert_eq!(data["cliContract"], 1);
    let paths: Vec<String> = data["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["path"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        paths,
        [
            "help",
            "describe",
            "version",
            "instance status",
            "instance start",
            "instance stop",
            "serve",
            "service status",
            "catalog subjects",
            "catalog core-codes",
            "filters options",
            "courses search",
            "courses show",
            "sections search",
            "sections show",
            "open status",
        ]
    );
    let overview = run(&package.cli(), &["help"]).stdout;
    for path in &paths {
        assert!(overview.contains(&format!("  {path} ")), "{path}");
        let words: Vec<&str> = path.split(' ').collect();
        let mut line = vec!["help"];
        line.extend_from_slice(&words);
        let help = run(&package.cli(), &line);
        assert_eq!(help.exit, 0, "{path}");
        let command = data["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["path"] == path.as_str())
            .unwrap();
        // The same table: every option and example describe lists is in the
        // help text, and every global option it names is described.
        for argument in command["arguments"].as_array().unwrap() {
            assert!(
                help.stdout.contains(argument["name"].as_str().unwrap()),
                "{path}: {argument}"
            );
        }
        for example in command["examples"].as_array().unwrap() {
            assert!(help.stdout.contains(example.as_str().unwrap()), "{path}");
        }
        for name in command["globalOptions"].as_array().unwrap() {
            assert!(
                data["globalOptions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|option| option["name"] == *name),
                "{path}: {name}"
            );
        }
    }

    // Every error code of both server sets, and the command line's own, with
    // an exit code, a retry rule and a hint.
    let codes: Vec<&serde_json::Value> = data["errorCodes"].as_array().unwrap().iter().collect();
    let listed = |code_set: &str, code: &str| {
        codes
            .iter()
            .find(|entry| entry["codeSet"] == code_set && entry["code"] == code)
            .copied()
    };
    for code in ApiErrorCode::ALL {
        let entry = listed("SHARED", code.wire_name()).unwrap_or_else(|| panic!("{code:?}"));
        assert_eq!(entry["source"], "SERVER");
    }
    for code in LocalApiErrorCode::ALL {
        let entry = listed("LOCAL", code.wire_name()).unwrap_or_else(|| panic!("{code:?}"));
        assert_eq!(entry["source"], "SERVER");
    }
    for code in [
        "USAGE_ERROR",
        "UNKNOWN_COMMAND",
        "INSTANCE_NOT_RUNNING",
        "INSTANCE_START_FAILED",
        "INSTANCE_START_TIMEOUT",
        "INSTANCE_UNREACHABLE",
        "INSTANCE_EXITED",
        "INSTANCE_IN_USE",
        "INSTANCE_STOP_TIMEOUT",
        "DISCOVERY_NOT_READY",
        "TERM_NOT_OFFERED",
        "TERM_NOT_PULLED",
        "SECTIONS_NOT_FOUND",
        "OUTPUT_TOO_LARGE",
        "RESPONSE_MALFORMED",
        "INTERNAL",
    ] {
        let entry = listed("CLI", code).unwrap_or_else(|| panic!("{code}"));
        assert_eq!(entry["source"], "CLI");
    }
    // Waiting can help with the first listing, not with a term the
    // instance does not offer or one nobody has pulled.
    for (code, exit, retryable) in [
        ("DISCOVERY_NOT_READY", 6, true),
        ("TERM_NOT_OFFERED", 4, false),
        ("TERM_NOT_PULLED", 4, false),
    ] {
        let entry = listed("CLI", code).unwrap();
        assert_eq!(entry["exitCode"], exit, "{code}");
        assert_eq!(entry["retryable"], retryable, "{code}");
    }
    assert_eq!(
        codes.len(),
        ApiErrorCode::ALL.len() + LocalApiErrorCode::ALL.len() + 16
    );
    for entry in &codes {
        let exit = entry["exitCode"]
            .as_u64()
            .unwrap_or_else(|| panic!("{entry}"));
        assert!((1..=8).contains(&exit), "{entry}");
        assert!(entry["retryable"].is_boolean(), "{entry}");
        assert!(
            entry["hint"].as_str().is_some_and(|hint| hint.len() > 20),
            "{entry}"
        );
    }
    let exits: Vec<u64> = data["exitCodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|exit| exit["code"].as_u64().unwrap())
        .collect();
    assert_eq!(exits, (0..=8).collect::<Vec<u64>>());
}

#[test]
fn version_reports_the_release_and_every_contract() {
    let package = Package::new("version");
    for line in [&["version"][..], &["--version"][..]] {
        let ran = run(&package.cli(), line);
        assert_eq!(ran.exit, 0);
        assert!(ran.stderr.is_empty());
        let document = ran.document();
        assert_eq!(document["command"], "version");
        assert_eq!(document["data"]["release"], env!("CARGO_PKG_VERSION"));
        assert_eq!(document["data"]["cliContract"], 1);
        let contracts = document["data"]["contracts"].as_object().unwrap();
        assert_eq!(
            contracts
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "apiProtocol",
                "catalog",
                "desiredWatch",
                "localInstance",
                "open",
                "query",
                "serviceStatus",
                "watch",
            ])
        );
        assert_eq!(contracts["query"], 3);
        assert_eq!(contracts["serviceStatus"], 2);
    }
    assert!(!package.paths.data_directory().exists());
}

#[test]
fn a_mistyped_command_line_writes_one_document_and_nothing_to_stderr() {
    let package = Package::new("usage");
    for (line, code) in [
        (&["nosuchcommand"][..], "UNKNOWN_COMMAND"),
        (&["instance", "strat"][..], "UNKNOWN_COMMAND"),
        (&["instance"][..], "USAGE_ERROR"),
        (&["--bogus"][..], "USAGE_ERROR"),
        (&["instance", "stop", "--wait", "soon"][..], "USAGE_ERROR"),
        (&["serve"][..], "USAGE_ERROR"),
        (&["help", "nosuchcommand"][..], "UNKNOWN_COMMAND"),
    ] {
        let ran = run(&package.cli(), line);
        assert_eq!(ran.exit, 2, "{line:?}: {}", ran.stdout);
        assert!(ran.stderr.is_empty(), "{line:?}: {}", ran.stderr);
        let document = ran.document();
        assert_eq!(document["ok"], false, "{line:?}");
        assert_eq!(document["error"]["code"], code, "{line:?}");
        assert_eq!(document["error"]["source"], "CLI");
        assert!(document["error"]["hint"].is_string());
    }
    // A usage error is written the way the line asked for, even when the
    // line itself is what is wrong.
    let pretty = run(&package.cli(), &["--pretty"]);
    assert_eq!(pretty.exit, 2);
    assert!(
        pretty.stdout.starts_with("{\n  \"cliContract\": 1,"),
        "{}",
        pretty.stdout
    );
    let document: serde_json::Value = serde_json::from_str(&pretty.stdout).unwrap();
    assert_eq!(document["error"]["code"], "USAGE_ERROR");
    assert!(
        !package.paths.data_directory().exists(),
        "a usage error starts nothing"
    );
}

/// A writer whose reader has gone, as a closed pipe is.
struct ClosedPipe;

impl Write for ClosedPipe {
    fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the reader is gone",
        ))
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the reader is gone",
        ))
    }
}

#[test]
fn a_caller_that_closed_stdout_gets_exit_1_and_no_panic() {
    let package = Package::new("closed-pipe");
    let mut stderr = Vec::new();
    for line in [&["version"][..], &["help"][..], &["nosuchcommand"][..]] {
        let exit = run_cli_with(
            line.iter().map(OsString::from).collect(),
            &package.cli(),
            &mut ClosedPipe,
            &mut stderr,
        );
        assert_eq!(exit, 1, "{line:?}");
    }
    assert!(stderr.is_empty());
}

#[test]
fn without_an_instance_status_and_stop_say_so_and_create_nothing() {
    let package = Package::new("absent");
    let status = run(&package.cli(), &["instance", "status"]);
    assert_eq!(status.exit, 0);
    let document = status.document();
    assert_eq!(
        document["data"],
        serde_json::json!({ "running": false, "lockRecord": "ABSENT" })
    );
    assert!(document["meta"].get("instance").is_none());

    let stop = run(&package.cli(), &["instance", "stop"]);
    assert_eq!(stop.exit, 0);
    assert_eq!(
        stop.document()["data"],
        serde_json::json!({ "stopped": false, "reason": "NOT_RUNNING", "lockRecord": "ABSENT" })
    );
    assert!(
        !package.paths.data_directory().exists(),
        "asking is not starting: no data folder"
    );
}

#[test]
fn a_record_without_an_instance_behind_it_is_reported_as_it_stands() {
    let package = Package::new("records");
    fs::create_dir_all(package.paths.data_directory()).unwrap();
    // A port nothing listens on any more.
    let dead_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    for (content, state) in [
        (String::new(), "EMPTY"),
        ("http://localhost:1/\n".to_owned(), "INVALID"),
        (format!("http://127.0.0.1:{dead_port}/\n"), "UNHEALTHY"),
    ] {
        fs::write(package.lock_path(), &content).unwrap();
        let ran = run(&package.cli(), &["instance", "status", "--timeout", "5s"]);
        assert_eq!(ran.exit, 0, "{content:?}: {}", ran.stdout);
        assert_eq!(ran.document()["data"]["lockRecord"], state, "{content:?}");
    }
}

/// Without a launcher able to start an instance the start fails at once
/// rather than after the start timeout. Off Windows the package's file is
/// not executable; on Windows the same file would make the shell show an
/// error window, so the real launch is covered by the process tests.
#[cfg(not(windows))]
#[test]
fn a_start_that_cannot_launch_fails_with_instance_start_failed() {
    let package = Package::new("cannot-launch");
    let started = Instant::now();
    let ran = run(
        &package.cli(),
        &["instance", "start", "--start-timeout", "30s"],
    );
    assert_eq!(ran.exit, 3, "{}", ran.stdout);
    assert_eq!(ran.document()["error"]["code"], "INSTANCE_START_FAILED");
    assert!(started.elapsed() < Duration::from_secs(20));
}

// ---------------------------------------------------------------------------
// A served runtime
// ---------------------------------------------------------------------------

/// A runtime on a loopback port that owns its package and, made by
/// [`Served::new`], has published its address there, as a started runtime
/// does.
struct Served {
    package: Package,
    prepared: PreparedLocalRuntime,
    server: LoopbackServer,
    lease: Option<PrimaryInstanceLease>,
    authority: String,
    origin: String,
    nonce: String,
}

impl Served {
    async fn new(label: &str) -> Self {
        Self::published(Package::new(label)).await
    }

    /// [`Served::new`] over a database that already holds course data:
    /// `ready` terms with the fixture course and `courses`, and `discovered`
    /// terms known to exist but with no data yet. The data is written in an
    /// earlier lifetime of the package's runtime, as a real database is: the
    /// runtime builds what it serves from the file when it opens.
    async fn seeded(
        label: &str,
        ready: &[&str],
        discovered: &[&str],
        courses: &[serde_json::Value],
    ) -> Self {
        let package = Package::new(label);
        let seeding = PreparedLocalRuntime::open(package.paths.clone()).unwrap();
        support::seed_query_scope_with(&seeding, ready, discovered, courses);
        drop(seeding);
        Self::published(package).await
    }

    async fn published(package: Package) -> Self {
        let mut served = Self::serving(package).await;
        let url = served.server.browser_url();
        served
            .lease
            .as_mut()
            .expect("the lease")
            .publish_browser_url(&url)
            .unwrap();
        served
    }

    /// A runtime serving with its package taken but its address not yet
    /// written: an empty record, as a starting runtime leaves it.
    async fn starting(label: &str) -> Self {
        Self::serving(Package::new(label)).await
    }

    async fn serving(package: Package) -> Self {
        let prepared = PreparedLocalRuntime::open(package.paths.clone()).unwrap();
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
        let LocalInstanceClaim::Primary(lease) =
            LocalInstanceClaim::acquire(&package.paths).unwrap()
        else {
            panic!("the test runtime must own its package");
        };
        let origin = server.origin().to_owned();
        let authority = origin.strip_prefix("http://").unwrap().to_owned();
        let nonce = prepared.nonce().as_str().to_owned();
        Self {
            package,
            prepared,
            server,
            lease: Some(lease),
            authority,
            origin,
            nonce,
        }
    }

    /// Does what the runtime's ordered shutdown ends with once an exit is
    /// asked for: lets the package go. Returns at once; a thread watches.
    fn release_on_exit_request(&mut self) -> std::thread::JoinHandle<bool> {
        self.publish_after_then_release_on_exit(None)
    }

    /// Writes the runtime's address into its empty record after `delay`,
    /// when one is given, as a starting runtime does once it serves; then
    /// lets the package go once an exit is asked for. Returns at once; a
    /// thread does both.
    fn publish_after_then_release_on_exit(
        &mut self,
        delay: Option<Duration>,
    ) -> std::thread::JoinHandle<bool> {
        let mut lease = self.lease.take().expect("the lease");
        let url = self.server.browser_url();
        let authority = self.authority.clone();
        std::thread::spawn(move || {
            if let Some(delay) = delay {
                std::thread::sleep(delay);
                lease.publish_browser_url(&url).unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                let instance = get_host_only(&authority, LOCAL_INSTANCE_PATH);
                if instance.contains("\"lifecycle\":\"EXITING\"") {
                    drop(lease);
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        })
    }

    async fn shutdown(self) {
        let Self {
            prepared,
            server,
            lease,
            ..
        } = self;
        server.shutdown().await.unwrap();
        drop(lease);
        drop(prepared);
    }
}

fn get_host_only(authority: &str, path: &str) -> String {
    let Ok(mut stream) = TcpStream::connect(authority) else {
        return String::new();
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let _ = write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    );
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

/// Opens a presence socket, says HELLO, waits to be counted, and HOLDS it.
/// Dropping the stream closes the page.
fn open_page(served: &Served) -> TcpStream {
    let mut stream = TcpStream::connect(&served.authority).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {LOCAL_PRESENCE_SOCKET_PATH}?session={} HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: bcsp.v1\r\n\r\n",
        served.nonce, served.authority, served.origin
    )
    .unwrap();
    stream.flush().unwrap();
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101"));
    let hello = "{\"protocolVersion\":1,\"messageId\":\"00000000-0000-4000-8000-000000000001\",\"payload\":{\"type\":\"HELLO\",\"tabId\":\"00000000-0000-4000-8000-0000000cc001\"}}";
    let payload = hello.as_bytes();
    let mask = [0x37_u8, 0xfa, 0x21, 0x3d];
    let mut frame = vec![0x81_u8, 0x80 | 126];
    frame.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4]),
    );
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();
    // Server frames: skip pings until the REGISTERED text frame.
    loop {
        let mut header = [0_u8; 2];
        stream.read_exact(&mut header).unwrap();
        let length = match usize::from(header[1] & 0x7f) {
            126 => {
                let mut extended = [0_u8; 2];
                stream.read_exact(&mut extended).unwrap();
                usize::from(u16::from_be_bytes(extended))
            }
            value => value,
        };
        let mut body = vec![0_u8; length];
        stream.read_exact(&mut body).unwrap();
        if header[0] & 0x0f == 0x1 {
            assert!(String::from_utf8_lossy(&body).contains("REGISTERED"));
            return stream;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_reports_the_served_runtime_without_its_session() {
    let served = Served::new("status").await;
    let ran = run_blocking(&served.package.cli(), &["instance", "status", "--verbose"]).await;
    assert_eq!(ran.exit, 0, "{}", ran.stdout);
    for text in [&ran.stdout, &ran.stderr] {
        assert!(
            !text.contains(&served.nonce),
            "the session never leaves the client"
        );
    }
    let document = ran.document();
    let data = &document["data"];
    assert_eq!(data["running"], true);
    assert_eq!(data["origin"], served.origin.as_str());
    assert_eq!(data["mode"], "BROWSER");
    assert_eq!(data["lifecycle"], "RUNNING");
    assert_eq!(data["release"], env!("CARGO_PKG_VERSION"));
    assert_eq!(data["pid"], std::process::id());
    assert_eq!(data["pages"], 0);
    assert_eq!(data["watchConnections"], 0);
    assert!(data["idleExit"].is_null());
    assert_eq!(data["unknownFields"], serde_json::json!([]));
    assert!(data.get("sessionNonce").is_none());
    let meta = &document["meta"];
    assert_eq!(meta["instance"]["origin"], served.origin.as_str());
    assert_eq!(meta["instance"]["launchedByThisCall"], false);
    assert_eq!(meta["warnings"], serde_json::json!([]));

    // instance start finds it rather than starting another.
    let start = run_blocking(&served.package.cli(), &["instance", "start"]).await;
    assert_eq!(start.exit, 0, "{}", start.stdout);
    let start = start.document();
    assert_eq!(start["data"]["launchedByThisCall"], false);
    assert_eq!(start["data"]["pid"], std::process::id());
    assert!(start["data"]["waitedMilliseconds"].as_u64().is_some());
    served.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_refuses_while_a_page_is_open_unless_forced() {
    let mut served = Served::new("stop-in-use").await;
    let page = open_page(&served);
    let refused = run_blocking(&served.package.cli(), &["instance", "stop"]).await;
    assert_eq!(refused.exit, 4, "{}", refused.stdout);
    let document = refused.document();
    assert_eq!(document["error"]["code"], "INSTANCE_IN_USE");
    assert_eq!(document["data"]["pages"], 1);
    assert_eq!(
        document["meta"]["instance"]["origin"],
        served.origin.as_str()
    );
    // Nothing was asked: the runtime is still running.
    assert!(
        get_host_only(&served.authority, LOCAL_INSTANCE_PATH).contains("\"lifecycle\":\"RUNNING\"")
    );

    let released = served.release_on_exit_request();
    let forced = run_blocking(
        &served.package.cli(),
        &["instance", "stop", "--force", "--wait", "20s"],
    )
    .await;
    assert_eq!(forced.exit, 0, "{}", forced.stdout);
    let document = forced.document();
    assert_eq!(document["data"]["stopped"], true);
    assert!(document["data"]["waitedMilliseconds"].as_u64().is_some());
    assert!(
        released.join().unwrap(),
        "the exit request reached the runtime"
    );
    assert!(!served.package.lock_path().exists());
    drop(page);
    served.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_asks_for_the_ordered_exit_and_waits_for_the_record_to_go() {
    let mut served = Served::new("stop").await;
    let released = served.release_on_exit_request();
    let ran = run_blocking(&served.package.cli(), &["instance", "stop", "--verbose"]).await;
    assert_eq!(ran.exit, 0, "{}", ran.stdout);
    assert!(!ran.stdout.contains(&served.nonce) && !ran.stderr.contains(&served.nonce));
    assert!(ran.stderr.contains("rbcsp: "), "--verbose writes notes");
    assert_eq!(ran.document()["data"]["stopped"], true);
    assert!(released.join().unwrap());
    assert!(!served.package.lock_path().exists());
    served.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_waits_for_an_instance_that_is_still_starting_and_stops_it() {
    let mut served = Served::starting("stop-starting").await;
    assert!(
        fs::read(served.package.lock_path()).unwrap().is_empty(),
        "a starting runtime's record is empty"
    );
    let released = served.publish_after_then_release_on_exit(Some(Duration::from_millis(500)));
    let started = Instant::now();
    let ran = run_blocking(
        &served.package.cli(),
        &["instance", "stop", "--wait", "20s", "--verbose"],
    )
    .await;
    assert_eq!(ran.exit, 0, "{}", ran.stdout);
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "{:?}",
        started.elapsed()
    );
    assert!(
        ran.stderr.contains("an instance is starting"),
        "{}",
        ran.stderr
    );
    let document = ran.document();
    assert_eq!(document["data"]["stopped"], true);
    assert_eq!(
        document["meta"]["instance"]["origin"],
        served.origin.as_str()
    );
    assert!(
        released.join().unwrap(),
        "the exit request reached the runtime"
    );
    assert!(!served.package.lock_path().exists());
    served.shutdown().await;
}

#[test]
fn stop_reports_a_timeout_when_a_record_stays_empty_until_wait() {
    let package = Package::new("stop-empty");
    fs::create_dir_all(package.paths.data_directory()).unwrap();
    fs::write(package.lock_path(), "").unwrap();
    let started = Instant::now();
    let ran = run(&package.cli(), &["instance", "stop", "--wait", "1s"]);
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(ran.exit, 3, "{}", ran.stdout);
    let document = ran.document();
    assert_eq!(document["error"]["code"], "INSTANCE_STOP_TIMEOUT");
    assert_eq!(document["error"]["retryable"], true);
    assert_eq!(document["error"]["details"][0]["kind"], "LOCK_RECORD");
    assert_eq!(document["error"]["details"][0]["state"], "EMPTY");
    assert!(
        fs::read(package.lock_path()).unwrap().is_empty(),
        "the record is left as it was"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_reports_a_timeout_when_the_record_stays() {
    let served = Served::new("stop-timeout").await;
    // The runtime accepts the request, but nothing lets the package go.
    let ran = run_blocking(&served.package.cli(), &["instance", "stop", "--wait", "1s"]).await;
    assert_eq!(ran.exit, 3, "{}", ran.stdout);
    let document = ran.document();
    assert_eq!(document["error"]["code"], "INSTANCE_STOP_TIMEOUT");
    assert_eq!(document["error"]["retryable"], true);
    assert!(document["error"]["retryAfterSeconds"].as_u64().is_some());
    // The exit was asked for, and nothing withdraws it.
    let status = run_blocking(&served.package.cli(), &["instance", "status"]).await;
    assert_eq!(status.document()["data"]["lifecycle"], "EXITING");
    served.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_bytes_is_range_checked_and_an_instance_report_fits_the_smallest_limit() {
    let served = Served::new("max-bytes").await;
    // The smallest limit accepted is larger than any instance report; a
    // limit below it is a usage error, not a truncated report.
    let ran = run_blocking(
        &served.package.cli(),
        &["instance", "status", "--max-bytes", "1000"],
    )
    .await;
    assert_eq!(ran.exit, 2);
    let ran = run_blocking(
        &served.package.cli(),
        &["instance", "status", "--max-bytes", "1024"],
    )
    .await;
    assert_eq!(ran.exit, 0, "{}", ran.stdout);
    assert!(ran.stdout.len() <= 1024);
    served.shutdown().await;
}

// ---------------------------------------------------------------------------
// The query commands
// ---------------------------------------------------------------------------

/// The current and next term of the Rutgers term window today, as the
/// instance computes them.
fn term_window() -> (String, String) {
    let window = RutgersTermWindow::at(OffsetDateTime::now_utc(), RutgersTermWindowScope::Local)
        .expect("the bundled calendar covers today");
    (
        window.current_term().as_str().to_owned(),
        window.next_term().as_str().to_owned(),
    )
}

/// A course beside the fixture course, with meetings whose times are given:
/// 10002 meets Monday 10:00-11:20, 10003 meets Monday and Wednesday
/// 14:00-15:20, and 10004 has one meeting with neither a day nor a time.
fn timetabled_course() -> serde_json::Value {
    let meeting = |day: &str, start: &str, end: &str| {
        json!({
            "meetingModeCode": "02",
            "meetingDay": day,
            "startTimeMilitary": start,
            "endTimeMilitary": end,
            "campusLocation": "NB"
        })
    };
    let section = |index: &str, number: &str, meetings: Vec<serde_json::Value>| {
        json!({
            "campusCode": support::FIXTURE_CAMPUS,
            "index": index,
            "number": number,
            "sectionCourseType": "T",
            "openStatus": false,
            "meetingTimes": meetings,
            "instructors": []
        })
    };
    json!({
        "campusCode": support::FIXTURE_CAMPUS,
        "courseString": "01:198:205",
        "subject": "198",
        "subjectDescription": "Computer Science",
        "courseNumber": "205",
        "title": "Availability Probe",
        "sections": [
            section("10002", "01", vec![meeting("M", "1000", "1120")]),
            section(
                "10003",
                "02",
                vec![meeting("M", "1400", "1520"), meeting("W", "1400", "1520")],
            ),
            section("10004", "03", vec![meeting("", "", "")]),
        ]
    })
}

/// A course whose one section, 10005, meets Monday 10:00-11:20 and once
/// more with neither a day nor a time.
fn partly_timetabled_course() -> serde_json::Value {
    let meeting = |day: &str, start: &str, end: &str| {
        json!({
            "meetingModeCode": "02",
            "meetingDay": day,
            "startTimeMilitary": start,
            "endTimeMilitary": end,
            "campusLocation": "NB"
        })
    };
    json!({
        "campusCode": support::FIXTURE_CAMPUS,
        "courseString": "01:198:206",
        "subject": "198",
        "subjectDescription": "Computer Science",
        "courseNumber": "206",
        "title": "Partly Scheduled Probe",
        "sections": [{
            "campusCode": support::FIXTURE_CAMPUS,
            "index": "10005",
            "number": "01",
            "sectionCourseType": "T",
            "openStatus": false,
            "meetingTimes": [meeting("M", "1000", "1120"), meeting("", "", "")],
            "instructors": []
        }]
    })
}

/// A served instance whose current term is READY with the fixture course
/// (section 10001, reported open) and [`timetabled_course`] (reported
/// closed), and whose next term is discovered with no course data yet.
struct Seeded {
    served: Served,
    current: String,
    next: String,
}

impl Seeded {
    async fn new(label: &str) -> Self {
        Self::with_courses(label, &[timetabled_course()]).await
    }

    /// [`Seeded::new`] with `courses` beside the fixture course instead.
    async fn with_courses(label: &str, courses: &[serde_json::Value]) -> Self {
        let (current, next) = term_window();
        let served = Served::seeded(label, &[&current], &[&next], courses).await;
        Self {
            served,
            current,
            next,
        }
    }

    /// The command line, with `--no-start`: no query here starts an
    /// instance.
    async fn run(&self, line: &[&str]) -> Ran {
        let mut line = line.to_vec();
        line.push("--no-start");
        run_blocking(&self.served.package.cli(), &line).await
    }

    /// The key of section `index` of the current term on the fixture campus.
    fn section(&self, index: &str) -> String {
        format!("{}/NB/{index}", self.current)
    }

    /// The key of course `code` of the current term on the fixture campus.
    fn course(&self, code: &str) -> String {
        format!("{}/NB/{code}", self.current)
    }

    async fn shutdown(self) {
        self.served.shutdown().await;
    }
}

/// The document of a command that succeeded.
fn succeeded(ran: &Ran) -> serde_json::Value {
    assert_eq!(ran.exit, 0, "{}", ran.stdout);
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
    let document = ran.document();
    assert_eq!(document["ok"], true, "{document}");
    document
}

/// The document of a command that failed with `exit` and `code`.
fn failed(ran: &Ran, exit: u8, code: &str) -> serde_json::Value {
    assert_eq!(ran.exit, exit, "{}", ran.stdout);
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
    let document = ran.document();
    assert_eq!(document["ok"], false, "{document}");
    assert_eq!(document["error"]["code"], code, "{document}");
    document
}

/// `field` of every item of `data.items`, in order.
fn item_texts(document: &serde_json::Value, field: &str) -> Vec<String> {
    document["data"]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{document}"))
        .iter()
        .map(|item| {
            item[field]
                .as_str()
                .unwrap_or_else(|| panic!("{field} of {item}"))
                .to_owned()
        })
        .collect()
}

/// The item of `data.items` whose `field` is `value`.
fn item<'a>(document: &'a serde_json::Value, field: &str, value: &str) -> &'a serde_json::Value {
    document["data"]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{document}"))
        .iter()
        .find(|item| item[field] == value)
        .unwrap_or_else(|| panic!("no item with {field} {value}: {document}"))
}

/// An open status as every command writes it: its state, the times it was
/// observed and counts as fresh until, its uncertainty, whether it was still
/// fresh, and its source, each present even when null.
fn assert_open_is_whole(open: &serde_json::Value, source: &str) {
    let fields = open.as_object().unwrap_or_else(|| panic!("{open}"));
    for key in [
        "state",
        "observedAt",
        "freshUntil",
        "uncertainty",
        "freshAtEvaluation",
        "source",
    ] {
        assert!(fields.contains_key(key), "no {key} in {open}");
    }
    assert!(
        ["OPEN", "CLOSED", "UNKNOWN"].contains(&open["state"].as_str().unwrap()),
        "{open}"
    );
    assert!(open["freshAtEvaluation"].is_boolean(), "{open}");
    assert_eq!(open["source"], source, "{open}");
}

/// The filters of a search on the fixture campus of `term` with nothing else
/// given.
fn fixture_campus_filters(term: &str) -> FilterRequestV1 {
    let mut input = FilterValuesInputV1::for_term(TermId::try_from(term).unwrap());
    input.campuses = vec![CampusCode::try_from(support::FIXTURE_CAMPUS).unwrap()];
    FilterRequestV1::new(NormalizedFilterValuesV1::try_new(input).unwrap())
}

/// The bytes of `data` in a compact document.
fn data_text(ran: &Ran) -> &str {
    let start = ran.stdout.find(",\"data\":").expect("a data member") + ",\"data\":".len();
    let end = ran.stdout.rfind(",\"meta\":").expect("a meta member");
    &ran.stdout[start..end]
}

/// The instance's answer to `payload` at `path`, asked directly, the way the
/// page asks: its status and its body.
fn served_answer<P: serde::Serialize>(served: &Served, path: &str, payload: &P) -> (u16, String) {
    let body = serde_json::to_string(&HttpRequestEnvelope::new(payload)).unwrap();
    let mut stream = TcpStream::connect(&served.authority).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nx-bcsp-session: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        served.authority,
        served.origin,
        served.nonce,
        body.len()
    )
    .unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .strip_prefix("HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|status| status.parse().ok())
        .unwrap_or_else(|| panic!("{response}"));
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    (status, body.to_owned())
}

/// The bytes of `data` in the instance's answer to `payload` at `path`, asked
/// directly, the way the page asks.
fn served_data<P: serde::Serialize>(served: &Served, path: &str, payload: &P) -> String {
    let (status, body) = served_answer(served, path, payload);
    assert_eq!(status, 200, "{body}");
    body.strip_prefix("{\"protocolVersion\":1,\"data\":")
        .and_then(|data| data.strip_suffix('}'))
        .unwrap_or_else(|| panic!("{body}"))
        .to_owned()
}

/// The status and error code the instance answers `payload` at `path` with,
/// asked directly.
fn served_error<P: serde::Serialize>(served: &Served, path: &str, payload: &P) -> (u16, String) {
    let (status, body) = served_answer(served, path, payload);
    let body: serde_json::Value =
        serde_json::from_str(&body).unwrap_or_else(|error| panic!("{error}: {body}"));
    let code = body["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("not an error: {body}"))
        .to_owned();
    (status, code)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_status_and_the_dictionaries_come_from_the_instance() {
    let seeded = Seeded::new("service").await;
    let (current, next) = (seeded.current.as_str(), seeded.next.as_str());

    let status = succeeded(&seeded.run(&["service", "status"]).await);
    assert_eq!(status["command"], "service status");
    assert_eq!(status["meta"]["view"], "summary");
    assert_eq!(
        status["meta"]["instance"]["origin"],
        seeded.served.origin.as_str()
    );
    assert_eq!(status["meta"]["instance"]["launchedByThisCall"], false);
    let data = &status["data"];
    assert_eq!(data["discovery"]["availability"], "CURRENT");
    assert!(data["discovery"]["lastSuccessAt"].is_string(), "{data}");
    assert!(data["discovery"]["errorCode"].is_null(), "{data}");
    assert_eq!(data["termWindow"]["currentTerm"], current);
    assert_eq!(data["termWindow"]["nextTerm"], next);
    for term in data["termWindow"]["visibleTerms"].as_array().unwrap() {
        assert!(term["label"].is_string(), "{term}");
        assert_eq!(term["unknownFields"], json!([]), "{term}");
    }
    let target = |key: String| {
        data["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|target| target["target"] == key.as_str())
            .unwrap_or_else(|| panic!("{key}: {data}"))
            .clone()
    };
    assert_eq!(target(format!("{current}/NB"))["usable"], true);
    assert_eq!(target(format!("{next}/NB"))["usable"], false);

    let full = succeeded(&seeded.run(&["service", "status", "--view", "full"]).await);
    assert_eq!(full["meta"]["view"], "full");
    assert_eq!(full["data"]["contractVersion"], 2);
    assert_eq!(full["data"]["runtime"], "LOCAL");
    assert_eq!(full["data"]["termWindow"]["currentTerm"], current);

    let subjects = succeeded(
        &seeded
            .run(&["catalog", "subjects", "--term", "current", "--campus", "nb"])
            .await,
    );
    assert!(subjects["meta"]["view"].is_null(), "one view only");
    assert_eq!(
        subjects["data"],
        json!({
            "term": current,
            "campuses": ["NB"],
            "items": [{
                "campus": "NB",
                "code": "198",
                "label": "Computer Science",
                "unknownFields": []
            }],
            "moreAvailable": false
        })
    );
    // --query looks in the code and the name, ignoring case; without
    // --campus every campus of the term is listed.
    let matched = succeeded(
        &seeded
            .run(&[
                "catalog", "subjects", "--term", current, "--query", "SCIENCE",
            ])
            .await,
    );
    assert_eq!(matched["data"]["campuses"], json!(["NB"]));
    assert_eq!(item_texts(&matched, "code"), ["198"]);
    let none = succeeded(
        &seeded
            .run(&[
                "catalog", "subjects", "--term", "current", "--query", "physics",
            ])
            .await,
    );
    assert_eq!(none["data"]["items"], json!([]));
    // The next term is listed but has no course data yet: its dictionaries
    // are not ready, which is said as a search says it, never as an empty
    // list.
    for line in [
        &["catalog", "subjects", "--term", "next"][..],
        &["catalog", "core-codes", "--term", next, "--campus", "nb"][..],
    ] {
        let line = [line, &["--wait-ready", "0s"][..]].concat();
        let document = failed(&seeded.run(&line).await, 6, "SEARCH_DATA_NOT_READY");
        assert_eq!(document["error"]["retryable"], true, "{line:?}");
        assert_eq!(document["error"]["retryAfterSeconds"], 2, "{line:?}");
        assert_eq!(
            document["error"]["details"],
            json!([{ "kind": "TARGET_NOT_READY", "target": { "campus": "NB", "term": next } }]),
            "{line:?}"
        );
        assert!(document.get("data").is_none(), "{line:?}: {document}");
    }

    let core = succeeded(
        &seeded
            .run(&["catalog", "core-codes", "--term", "current"])
            .await,
    );
    assert_eq!(core["data"]["campuses"], json!(["NB"]));
    assert_eq!(
        core["data"]["items"],
        json!([]),
        "the fixture has no core codes"
    );

    let options = succeeded(
        &seeded
            .run(&[
                "filters", "options", "keyword", "--term", "current", "--campus", "NB", "--query",
                "syn",
            ])
            .await,
    );
    assert_eq!(options["meta"]["view"], "summary");
    assert_eq!(options["data"]["field"], "KEYWORD");
    assert_eq!(item_texts(&options, "value"), ["synthetic"]);
    let full = succeeded(
        &seeded
            .run(&[
                "filters", "options", "keyword", "--term", "current", "--campus", "NB", "--query",
                "syn", "--view", "full",
            ])
            .await,
    );
    assert_eq!(full["data"]["options"][0]["value"], "synthetic");
    // Without --query the request carries "query": null, where the page
    // leaves the member out; the instance reads both as no query.
    let levels = succeeded(
        &seeded
            .run(&[
                "filters",
                "options",
                "course-level",
                "--term",
                "current",
                "--campus",
                "NB",
            ])
            .await,
    );
    assert_eq!(levels["data"]["field"], "COURSE_LEVEL");
    assert!(levels["data"]["items"].is_array(), "{levels}");
    seeded.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn searches_answer_with_a_summary_and_the_full_view_is_the_instances_data() {
    let seeded = Seeded::new("search").await;
    let current = seeded.current.as_str();

    // The full views: the data of each is, byte for byte, what the instance
    // sends the page for the same request.
    let full = seeded
        .run(&[
            "courses", "search", "--term", "current", "--campus", "NB", "--view", "full",
        ])
        .await;
    succeeded(&full);
    let request = CourseQueryRequestV1 {
        filters: fixture_campus_filters(current),
        page: PageRequestV1::try_new(1, 10).unwrap(),
        sort: CourseSortV1 {
            field: CourseSortFieldV1::Relevance,
            direction: SortDirectionV1::Descending,
        },
    };
    assert_eq!(
        data_text(&full),
        served_data(&seeded.served, PRODUCT_COURSE_SEARCH_PATH, &request)
    );
    let full = seeded
        .run(&[
            "sections", "search", "--term", current, "--campus", "NB", "--view", "full",
        ])
        .await;
    succeeded(&full);
    let request = SectionQueryRequestV1 {
        filters: fixture_campus_filters(current),
        page: PageRequestV1::try_new(1, 20).unwrap(),
        sort: SectionSortV1 {
            field: SectionSortFieldV1::SectionIndex,
            direction: SortDirectionV1::Ascending,
        },
    };
    assert_eq!(
        data_text(&full),
        served_data(&seeded.served, PRODUCT_SECTION_SEARCH_PATH, &request)
    );

    let courses = succeeded(
        &seeded
            .run(&[
                "courses",
                "search",
                "--term",
                "current",
                "--campus",
                "NB",
                "--sections-per-course",
                "2",
            ])
            .await,
    );
    assert_eq!(courses["meta"]["view"], "summary");
    assert_eq!(
        courses["data"]["page"],
        json!({ "page": 1, "pageSize": 10, "total": 2, "totalPages": 1 })
    );
    let mut listed = item_texts(&courses, "course");
    listed.sort();
    assert_eq!(
        listed,
        [seeded.course("01:198:111"), seeded.course("01:198:205")]
    );
    let fixture = item(&courses, "code", "01:198:111");
    assert_eq!(fixture["title"], "Synthetic Course");
    assert_eq!(fixture["sections"]["total"], 1);
    assert_eq!(
        fixture["sample"][0]["section"],
        seeded.section(support::FIXTURE_SECTION_INDEX)
    );
    let probe = item(&courses, "code", "01:198:205");
    assert_eq!(probe["title"], "Availability Probe");
    assert_eq!(probe["sections"]["total"], 3);
    assert_eq!(probe["sections"]["byState"]["OPEN"], 0);
    assert_eq!(probe["sample"].as_array().unwrap().len(), 2);
    for course in courses["data"]["items"].as_array().unwrap() {
        for sample in course["sample"].as_array().unwrap() {
            assert_open_is_whole(&sample["open"], "QUERY");
            // Each sampled section says whether it met every filter itself.
            assert_eq!(
                sample["match"],
                json!({ "outcome": "MATCH", "uncertainFilters": [] }),
                "{sample}"
            );
        }
    }

    let sections = succeeded(
        &seeded
            .run(&["sections", "search", "--term", "current", "--campus", "NB"])
            .await,
    );
    assert_eq!(
        item_texts(&sections, "section"),
        ["10001", "10002", "10003", "10004"].map(|index| seeded.section(index))
    );
    let monday = item(&sections, "section", &seeded.section("10002"));
    assert_eq!(monday["course"], seeded.course("01:198:205"));
    assert_eq!(monday["title"], "Availability Probe");
    assert_eq!(monday["sectionNumber"], "01");
    assert_eq!(monday["meetings"][0]["days"], json!(["MON"]));
    assert_eq!(monday["meetings"][0]["start"], "10:00");
    assert_eq!(monday["meetings"][0]["end"], "11:20");
    assert_eq!(
        monday["match"],
        json!({ "outcome": "MATCH", "uncertainFilters": [] })
    );
    for section in sections["data"]["items"].as_array().unwrap() {
        assert_open_is_whole(&section["open"], "QUERY");
    }

    // --max-bytes drops whole sections from the end, and says how many.
    let whole = seeded
        .run(&["sections", "search", "--term", "current", "--campus", "NB"])
        .await;
    let limit = whole.stdout.len() - 100;
    let limited = seeded
        .run(&[
            "sections",
            "search",
            "--term",
            "current",
            "--campus",
            "NB",
            "--max-bytes",
            &limit.to_string(),
        ])
        .await;
    let document = succeeded(&limited);
    assert!(limited.stdout.len() <= limit);
    let truncated = &document["data"]["truncated"];
    assert_eq!(truncated["reason"], "MAX_BYTES", "{document}");
    let returned = usize::try_from(truncated["returned"].as_u64().unwrap()).unwrap();
    let omitted = usize::try_from(truncated["omitted"].as_u64().unwrap()).unwrap();
    assert_eq!(returned + omitted, 4);
    assert!(omitted >= 1);
    assert_eq!(
        item_texts(&document, "section"),
        item_texts(&sections, "section")[..returned]
    );
    seeded.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn show_finds_a_key_and_ends_with_exit_5_for_one_the_course_data_lacks() {
    let seeded = Seeded::new("show").await;
    let current = seeded.current.as_str();

    let full = seeded
        .run(&["courses", "show", "current/nb/01:198:205", "--view", "full"])
        .await;
    succeeded(&full);
    let key = CourseGroupKey::try_new(current, "NB", "01:198:205").unwrap();
    assert_eq!(
        data_text(&full),
        served_data(
            &seeded.served,
            PRODUCT_COURSE_DETAIL_PATH,
            &CourseDetailRequestV1::new(key)
        )
    );
    let full = seeded
        .run(&[
            "sections",
            "show",
            &seeded.section("10002"),
            "--view",
            "full",
        ])
        .await;
    succeeded(&full);
    let key = SectionKey::try_new(current, "NB", "10002").unwrap();
    assert_eq!(
        data_text(&full),
        served_data(
            &seeded.served,
            PRODUCT_SECTION_DETAIL_PATH,
            &SectionDetailRequestV1::new(key)
        )
    );

    let course = succeeded(
        &seeded
            .run(&["courses", "show", "current/NB/01:198:205"])
            .await,
    );
    let data = &course["data"];
    assert_eq!(data["course"], seeded.course("01:198:205"));
    assert_eq!(data["code"], "01:198:205");
    let variants = data["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 1);
    assert_eq!(variants[0]["title"], "Availability Probe");
    let sections: Vec<&str> = variants[0]["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| section["section"].as_str().unwrap())
        .collect();
    assert_eq!(
        sections,
        ["10002", "10003", "10004"].map(|index| seeded.section(index))
    );
    for section in variants[0]["sections"].as_array().unwrap() {
        assert_open_is_whole(&section["open"], "QUERY");
    }

    let section = succeeded(
        &seeded
            .run(&["sections", "show", &format!("{current}/nb/10003")])
            .await,
    );
    let data = &section["data"];
    assert_eq!(data["section"], seeded.section("10003"));
    assert_eq!(data["course"], seeded.course("01:198:205"));
    let days: Vec<&serde_json::Value> = data["meetings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|meeting| &meeting["days"])
        .collect();
    assert_eq!(days, [&json!(["MON"]), &json!(["WED"])]);
    assert_open_is_whole(&data["open"], "QUERY");
    // A meeting given with an empty day and no times: the days are stated
    // empty, and the times are not known, so they are null and named.
    let unscheduled = succeeded(
        &seeded
            .run(&["sections", "show", &seeded.section("10004")])
            .await,
    );
    let meeting = &unscheduled["data"]["meetings"][0];
    assert_eq!(meeting["days"], json!([]), "{meeting}");
    assert!(meeting["start"].is_null(), "{meeting}");
    assert!(meeting["end"].is_null(), "{meeting}");
    assert_eq!(
        meeting["unknownFields"],
        json!(["start", "end"]),
        "{meeting}"
    );

    // A key that names nothing: exit 5, with the instance's own code.
    let document = failed(
        &seeded
            .run(&["courses", "show", "current/NB/01:198:999"])
            .await,
        5,
        "INVALID_COURSE_GROUP_KEY",
    );
    assert_eq!(document["error"]["httpStatus"], 404);
    assert_eq!(document["error"]["source"], "SERVER");
    assert_eq!(document["meta"]["view"], "summary");
    let document = failed(
        &seeded.run(&["sections", "show", "current/NB/99999"]).await,
        5,
        "SECTION_NOT_FOUND",
    );
    assert_eq!(document["error"]["httpStatus"], 404);
    seeded.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_status_reports_each_section_and_lists_the_keys_not_found() {
    let seeded = Seeded::new("open").await;
    let current = seeded.current.as_str();
    let fixture = seeded.section(support::FIXTURE_SECTION_INDEX);
    let closed = seeded.section("10002");

    let ran = seeded
        .run(&[
            "open",
            "status",
            "current/NB/10001",
            &closed,
            "current/nb/99999",
            &fixture,
        ])
        .await;
    let document = succeeded(&ran);
    let data = &document["data"];
    let sections: Vec<&str> = data["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["section"].as_str().unwrap())
        .collect();
    assert_eq!(sections, [fixture.as_str(), closed.as_str()]);
    assert_eq!(data["notFound"], json!([seeded.section("99999")]));
    // The fixture's open pull reports 10001 open, and so every other section
    // closed.
    assert_eq!(data["sections"][0]["open"]["state"], "OPEN");
    assert_eq!(data["sections"][1]["open"]["state"], "CLOSED");
    for item in data["sections"].as_array().unwrap() {
        let open = &item["open"];
        assert_open_is_whole(open, "OPEN_STATUS");
        for key in ["freshness", "lastKnownGoodAgeSeconds", "ageSeconds"] {
            assert!(open.get(key).is_some(), "no {key} in {open}");
        }
        assert!(open["observedAt"].is_string(), "{open}");
        assert!(open["freshUntil"].is_string(), "{open}");
        assert_eq!(item["unknownFields"], json!([]), "{item}");
    }
    let targets = data["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0]["target"], format!("{current}/NB"));
    assert!(targets[0]["freshness"]["observedAt"].is_string());
    assert_eq!(targets[0]["unknownFields"], json!([]));

    let full = succeeded(
        &seeded
            .run(&["open", "status", &fixture, "--view", "full"])
            .await,
    );
    let answers = full["data"].as_array().unwrap();
    assert_eq!(answers.len(), 1, "one request for one term and campus");
    assert_eq!(answers[0]["sections"].as_array().unwrap().len(), 1);

    // None found: exit 5, with the keys in data.
    let document = failed(
        &seeded
            .run(&["open", "status", "current/NB/99998", "current/NB/99999"])
            .await,
        5,
        "SECTIONS_NOT_FOUND",
    );
    assert_eq!(document["error"]["source"], "CLI");
    assert_eq!(
        document["data"]["notFound"],
        json!([seeded.section("99998"), seeded.section("99999")])
    );
    seeded.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_values_end_with_exit_4_and_data_not_ready_with_exit_6() {
    let seeded = Seeded::new("refused").await;
    let next = seeded.next.as_str();

    // A subject the term's course data does not have.
    let document = failed(
        &seeded
            .run(&[
                "courses",
                "search",
                "--term",
                "current",
                "--campus",
                "NB",
                "--subject",
                "999",
            ])
            .await,
        4,
        "INVALID_FILTER_OPTION",
    );
    assert_eq!(document["error"]["httpStatus"], 400);
    assert_eq!(document["error"]["source"], "SERVER");
    assert_eq!(document["error"]["retryable"], false);
    // A campus outside the product's campuses, and a term outside the window.
    failed(
        &seeded
            .run(&["sections", "search", "--term", "current", "--campus", "XX"])
            .await,
        4,
        "INVALID_FILTER",
    );
    failed(
        &seeded
            .run(&["courses", "search", "--term", "fall-2020", "--campus", "NB"])
            .await,
        4,
        "INVALID_FILTER",
    );
    // The same term without a campus: the instance answers that it has no
    // campus of the term to search (CATALOG_NOT_READY), which no wait
    // changes for a term outside its window, so the command ends at once.
    let started = Instant::now();
    let document = failed(
        &seeded
            .run(&["courses", "search", "--term", "fall-2020"])
            .await,
        4,
        "TERM_NOT_OFFERED",
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "nothing awaited"
    );
    assert_eq!(document["error"]["source"], "CLI");
    assert_eq!(document["error"]["retryable"], false);
    assert_eq!(
        document["error"]["details"],
        json!([
            { "kind": "ARGUMENT", "name": "--term" },
            { "kind": "TERM", "term": "92020", "inTermWindow": false }
        ])
    );

    // A value that cannot be right is refused before anything is sent.
    let document = failed(
        &seeded
            .run(&["courses", "search", "--term", "current", "--page-size", "0"])
            .await,
        2,
        "USAGE_ERROR",
    );
    assert_eq!(document["error"]["source"], "CLI");
    assert_eq!(
        document["error"]["details"][0]["name"], "--page-size",
        "{document}"
    );
    assert!(
        document["meta"].get("instance").is_none(),
        "nothing was sent"
    );
    failed(
        &seeded.run(&["sections", "search", "--campus", "NB"]).await,
        2,
        "USAGE_ERROR",
    );

    // The next term is known, but its course data is not there yet.
    let started = Instant::now();
    let document = failed(
        &seeded
            .run(&[
                "courses",
                "search",
                "--term",
                "next",
                "--campus",
                "NB",
                "--wait-ready",
                "0s",
            ])
            .await,
        6,
        "SEARCH_DATA_NOT_READY",
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "nothing awaited"
    );
    assert_eq!(document["error"]["httpStatus"], 503);
    assert_eq!(document["error"]["retryable"], true);
    assert_eq!(document["error"]["retryAfterSeconds"], 2);
    assert_eq!(
        document["error"]["details"],
        json!([{ "kind": "TARGET_NOT_READY", "target": { "campus": "NB", "term": next } }])
    );
    // --wait-ready asks again every 2 seconds for as long as it allows.
    let started = Instant::now();
    failed(
        &seeded
            .run(&[
                "sections",
                "show",
                &format!("{next}/NB/10001"),
                "--wait-ready",
                "3s",
            ])
            .await,
        6,
        "SEARCH_DATA_NOT_READY",
    );
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(2), "{waited:?}");
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    seeded.shutdown().await;
}

/// An instance that has not listed its terms and campuses yet, as one in a
/// data folder that has never had a listing: service status says so, and
/// the instance itself refuses every campus as INVALID_FILTER and has no
/// campus to search without one (CATALOG_NOT_READY). The command line waits
/// for the listing for --wait-ready, and then ends with DISCOVERY_NOT_READY
/// (exit 6), never with an empty list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn before_its_first_listing_an_instance_is_waited_for_and_then_reported() {
    let served = Served::new("unlisted").await;
    let cli = served.package.cli();
    let status = succeeded(&run_blocking(&cli, &["service", "status", "--no-start"]).await);
    assert_eq!(status["data"]["level"], "INITIALIZING");
    let unlisted = json!({
        "availability": "UNAVAILABLE_NO_FIRST_SUCCESS",
        "lastSuccessAt": null,
        "errorCode": null
    });
    assert_eq!(status["data"]["discovery"], unlisted);

    // What the instance itself answers, asked the way the page asks.
    let (current, _) = term_window();
    let every_campus = FilterRequestV1::new(
        NormalizedFilterValuesV1::try_new(FilterValuesInputV1::for_term(
            TermId::try_from(current.as_str()).unwrap(),
        ))
        .unwrap(),
    );
    let search = |filters: FilterRequestV1| CourseQueryRequestV1 {
        filters,
        page: PageRequestV1::try_new(1, 10).unwrap(),
        sort: CourseSortV1 {
            field: CourseSortFieldV1::Relevance,
            direction: SortDirectionV1::Descending,
        },
    };
    let path = PRODUCT_COURSE_SEARCH_PATH;
    assert_eq!(
        served_error(&served, path, &search(fixture_campus_filters(&current))),
        (400, "INVALID_FILTER".to_owned())
    );
    assert_eq!(
        served_error(&served, path, &search(every_campus)),
        (503, "CATALOG_NOT_READY".to_owned())
    );

    for line in [
        &["courses", "search", "--term", "current", "--campus", "NB"][..],
        &["courses", "search", "--term", "current"][..],
        &["sections", "search", "--term", "current", "--campus", "NB"][..],
        &[
            "filters", "options", "keyword", "--term", "current", "--campus", "NB",
        ][..],
        &["courses", "show", "current/NB/01:198:111"][..],
        &["sections", "show", "current/NB/10001"][..],
        &["open", "status", "current/NB/10001"][..],
        &["catalog", "subjects", "--term", "current"][..],
        &[
            "catalog",
            "core-codes",
            "--term",
            "current",
            "--campus",
            "NB",
        ][..],
    ] {
        let line = [line, &["--wait-ready", "0s", "--no-start"][..]].concat();
        let document = failed(&run_blocking(&cli, &line).await, 6, "DISCOVERY_NOT_READY");
        let error = &document["error"];
        assert_eq!(error["source"], "CLI", "{line:?}");
        assert_eq!(error["retryable"], true, "{line:?}");
        assert_eq!(error["retryAfterSeconds"], 2, "{line:?}");
        assert_eq!(
            error["details"],
            json!([{
                "kind": "DISCOVERY",
                "availability": "UNAVAILABLE_NO_FIRST_SUCCESS",
                "errorCode": null
            }]),
            "{line:?}"
        );
        assert!(document.get("data").is_none(), "{line:?}: {document}");
    }

    // --wait-ready is spent asking again every 2 seconds.
    let started = Instant::now();
    failed(
        &run_blocking(
            &cli,
            &[
                "sections",
                "show",
                "current/NB/10001",
                "--wait-ready",
                "3s",
                "--no-start",
            ],
        )
        .await,
        6,
        "DISCOVERY_NOT_READY",
    );
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(2), "{waited:?}");
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    served.shutdown().await;
}

/// The visible terms of today's window the instance does not prepare by
/// itself: the ones before the current term and the one after the next.
fn pulled_only_terms() -> Vec<String> {
    let window = RutgersTermWindow::at(OffsetDateTime::now_utc(), RutgersTermWindowScope::Local)
        .expect("the bundled calendar covers today");
    window
        .visible_terms()
        .iter()
        .filter(|term| !term.auto_managed())
        .map(|term| term.term().as_str().to_owned())
        .collect()
}

/// A term the instance prepares only once it is pulled in the page waits
/// for nobody; a term outside the window, or one Rutgers has not published,
/// has no campus. Each of these ends a command at once, with the default
/// --wait-ready, and none is reported as an empty list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terms_no_wait_can_ready_end_the_command_at_once() {
    let (current, next) = term_window();
    let pulled_only = pulled_only_terms();
    // One such term Rutgers has listed, with no course data, and one it has
    // not listed at all, which a listing this fresh calls unpublished.
    let manual = pulled_only.last().expect("a term after the next").clone();
    let unlisted = pulled_only
        .first()
        .expect("a term before the current")
        .clone();
    assert_ne!(manual, unlisted);
    let served = Served::seeded("pulled", &[&current], &[&next, &manual], &[]).await;
    let cli = served.package.cli();
    let run = |line: Vec<String>| {
        let mut line = line;
        line.push("--no-start".to_owned());
        let cli = cli.clone();
        async move {
            let words: Vec<&str> = line.iter().map(String::as_str).collect();
            let started = Instant::now();
            let ran = run_blocking(&cli, &words).await;
            (ran, started.elapsed())
        }
    };
    let words = |line: &[&str]| {
        line.iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>()
    };

    // The service status the decision rests on.
    let status = succeeded(&run(words(&["service", "status"])).await.0);
    let visible = |term: &str| {
        status["data"]["termWindow"]["visibleTerms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["term"] == term)
            .unwrap_or_else(|| panic!("{term}: {status}"))
            .clone()
    };
    assert_eq!(visible(&manual)["autoManaged"], false);
    assert_eq!(visible(&manual)["manualPullAllowed"], true);
    assert_eq!(visible(&manual)["publication"], "PUBLISHED");
    assert_eq!(visible(&unlisted)["publication"], "UNPUBLISHED");
    let target = status["data"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["target"] == format!("{manual}/NB"))
        .unwrap()
        .clone();
    assert_eq!(target["usable"], false, "{target}");
    assert_eq!(target["workState"], "IDLE", "{target}");

    // Not pulled: the instance answers SEARCH_DATA_NOT_READY and asks for no
    // download of the target, so the command does not wait.
    let section = format!("{manual}/NB/10001");
    for line in [
        words(&["courses", "search", "--term", &manual, "--campus", "NB"]),
        words(&["sections", "show", &section]),
        words(&["open", "status", &section]),
        words(&[
            "filters", "options", "keyword", "--term", &manual, "--campus", "NB",
        ]),
        words(&["catalog", "subjects", "--term", &manual]),
    ] {
        let (ran, took) = run(line.clone()).await;
        let document = failed(&ran, 4, "TERM_NOT_PULLED");
        assert!(took < Duration::from_secs(2), "{line:?}: {took:?}");
        let error = &document["error"];
        assert_eq!(error["source"], "CLI", "{line:?}");
        assert_eq!(error["retryable"], false, "{line:?}");
        assert!(error.get("retryAfterSeconds").is_none(), "{line:?}");
        assert_eq!(
            error["details"],
            json!([
                {
                    "kind": "TERM",
                    "term": manual,
                    "inTermWindow": true,
                    "publication": "PUBLISHED",
                    "autoManaged": false,
                    "manualPullAllowed": true
                },
                { "kind": "TARGET_NOT_READY", "target": { "campus": "NB", "term": manual } }
            ]),
            "{line:?}"
        );
    }

    // No campus: outside the window, or not published.
    for (term, in_window) in [("92020", false), (unlisted.as_str(), true)] {
        for line in [
            words(&["courses", "search", "--term", term]),
            words(&["sections", "search", "--term", term]),
            words(&["catalog", "core-codes", "--term", term]),
        ] {
            let (ran, took) = run(line.clone()).await;
            let document = failed(&ran, 4, "TERM_NOT_OFFERED");
            assert!(took < Duration::from_secs(2), "{line:?}: {took:?}");
            let details = &document["error"]["details"];
            assert_eq!(details[0], json!({ "kind": "ARGUMENT", "name": "--term" }));
            assert_eq!(details[1]["term"], term, "{line:?}");
            assert_eq!(details[1]["inTermWindow"], in_window, "{line:?}");
            if in_window {
                assert_eq!(details[1]["publication"], "UNPUBLISHED", "{line:?}");
            }
        }
        // Naming a campus, the instance refuses the term itself.
        let (ran, _) = run(words(&[
            "catalog", "subjects", "--term", term, "--campus", "NB",
        ]))
        .await;
        failed(&ran, 4, "INVALID_FILTER");
    }

    // The term the instance prepares by itself is still waited for, and
    // the current term is listed.
    let (ran, _) = run(words(&[
        "catalog",
        "subjects",
        "--term",
        &next,
        "--campus",
        "NB",
        "--wait-ready",
        "0s",
    ]))
    .await;
    failed(&ran, 6, "SEARCH_DATA_NOT_READY");
    let (ran, _) = run(words(&["catalog", "subjects", "--term", &current])).await;
    let subjects = succeeded(&ran);
    assert_eq!(subjects["data"]["campuses"], json!(["NB"]));
    assert_eq!(item_texts(&subjects, "code"), ["198"]);
    served.shutdown().await;
}

/// `line` with `option` given once for each of `values`.
fn with_each<'a>(line: &[&'a str], option: &'a str, values: &[&'a str]) -> Vec<&'a str> {
    let mut line = line.to_vec();
    for &value in values {
        line.extend([option, value]);
    }
    line
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keyword_is_accepted_only_as_a_word_or_course_of_the_terms_data() {
    let seeded = Seeded::new("keyword").await;
    let search = |keywords| {
        with_each(
            &["courses", "search", "--term", "current", "--campus", "NB"],
            "--keyword",
            keywords,
        )
    };
    for (keywords, expected) in [
        // A word of a course's text, in any ASCII case.
        (&["synthetic"][..], &["01:198:111"][..]),
        (&["SYNTHETIC"][..], &["01:198:111"][..]),
        (&["probe"][..], &["01:198:205"][..]),
        // A course string.
        (&["01:198:205"][..], &["01:198:205"][..]),
        // Several keywords, given apart or in one value: a course has every
        // one of them.
        (&["synthetic", "course"][..], &["01:198:111"][..]),
        (&["synthetic course"][..], &["01:198:111"][..]),
        (&["synthetic", "probe"][..], &[][..]),
    ] {
        let document = succeeded(&seeded.run(&search(keywords)).await);
        let mut codes = item_texts(&document, "code");
        codes.sort();
        assert_eq!(codes, expected, "{keywords:?}");
    }
    // Any other word is refused, even a part of a word that is there.
    for keywords in [
        &["zzzqqq"][..],
        &["synth"][..],
        &["synthetic", "zzzqqq"][..],
    ] {
        let document = failed(
            &seeded.run(&search(keywords)).await,
            4,
            "INVALID_FILTER_OPTION",
        );
        assert_eq!(document["error"]["httpStatus"], 400, "{keywords:?}");
    }
    seeded.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn available_keeps_a_section_whose_every_timed_meeting_fits_one_window_of_its_day() {
    let seeded = Seeded::with_courses(
        "available",
        &[timetabled_course(), partly_timetabled_course()],
    )
    .await;
    let matched = json!({ "outcome": "MATCH", "uncertainFilters": [] });
    let uncertain = json!({ "outcome": "UNCERTAIN", "uncertainFilters": ["FLT-S06"] });
    // `partly`: whether 10005 stays, uncertain -- its Monday meeting fits,
    // and its other meeting has no time to compare. When the Monday meeting
    // does not fit, the meeting without a time does not keep it in.
    for (windows, fitting, partly) in [
        (&["MON@09:00-12:00"][..], &["10002"][..], true),
        // Both ends of a window count as inside it.
        (&["MON@10:00-11:20"][..], &["10002"][..], true),
        (&["MON@10:30-12:00"][..], &[][..], false),
        // Windows are not joined: neither holds the whole meeting.
        (&["MON@10:00-10:40", "MON@10:40-11:20"][..], &[][..], false),
        // Every meeting needs a window on its own day.
        (&["MON@13:00-16:00"][..], &[][..], false),
        (
            &["MON@13:00-16:00", "WED@13:00-16:00"][..],
            &["10003"][..],
            false,
        ),
        (
            &["monday@09:00-16:00", "Wednesday@09:00-16:00"][..],
            &["10002", "10003"][..],
            true,
        ),
        (&["TUE@00:00-24:00"][..], &[][..], false),
    ] {
        let line = with_each(
            &["sections", "search", "--term", "current", "--campus", "NB"],
            "--available",
            windows,
        );
        let document = succeeded(&seeded.run(&line).await);
        let outcomes: BTreeMap<String, serde_json::Value> = document["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["section"].as_str().unwrap().to_owned(),
                    item["match"].clone(),
                )
            })
            .collect();
        let mut expected: BTreeMap<String, serde_json::Value> = fitting
            .iter()
            .map(|index| (seeded.section(index), matched.clone()))
            .collect();
        // Without a meeting time to compare, a section stays in, uncertain on
        // FLT-S06: 10001 has no meetings, and 10004 one with no day or time.
        for index in ["10001", "10004"] {
            expected.insert(seeded.section(index), uncertain.clone());
        }
        if partly {
            expected.insert(seeded.section("10005"), uncertain.clone());
        }
        assert_eq!(outcomes, expected, "{windows:?}");
    }
    seeded.shutdown().await;
}
