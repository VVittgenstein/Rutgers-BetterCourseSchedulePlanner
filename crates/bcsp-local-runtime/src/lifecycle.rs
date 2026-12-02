use std::ffi::OsStr;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bcsp_application::{
    LoopbackServer, LoopbackServerError, OfficialRefreshRuntime, OfficialRefreshRuntimeBuildError,
    OpenRuntimeSnapshotRegistry, RouteExtension, SecondaryWebSocketRoute, ServiceStatusRegistry,
    SessionNonce, SharedWatchSocket, TargetRefreshDemand, WebSocketExtension,
    spawn_loopback_server_with_sockets,
};
use bcsp_local_user_state::{PersonalStateStore, WalCheckpointMode};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::OffsetDateTime;
use tokio::sync::watch;

use crate::{
    DesiredWatchCoordinator, ExistingLocalInstance, LOCAL_IDLE_EXIT_COUNTDOWN,
    LOCAL_INSTANCE_CONTRACT_VERSION, LOCAL_PRESENCE_SOCKET_PATH, LocalBootstrapError, LocalConsole,
    LocalConsoleEvent, LocalConsoleLocale, LocalExitReason, LocalHeadlessIdleExit,
    LocalInstanceClaim, LocalInstanceError, LocalInstanceIdleExitV1, LocalInstanceLifecycleV1,
    LocalInstanceV1, LocalPathError, LocalPresencePhase, LocalPresenceRoute,
    LocalRefreshPolicyProvider, LocalRouteExtension, LocalRuntimeCore, LocalRuntimePaths,
    LocalRuntimeState, LocalSurfaceFailure, LocalWatchRoute, OperationalGate, PersonalSurface,
    PrimaryInstanceLease, create_local_runtime_core,
    extension::LocalInstanceSource,
    history::LocalWatchHistorySink,
    presence::LocalApiActivity,
    product::{
        LOCAL_PREPARED_ADMISSION_WAIT, LocalConnectionInventory, LocalProductRefreshResources,
        LocalRefreshStorageAccess, create_local_product_routes, start_local_product_refresh,
    },
    watch::create_local_watch_socket_with_history,
};

const EXISTING_INSTANCE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// How this runtime was started, as the instance route reports it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LocalLaunchMode {
    /// Started by the user with no arguments. It opens a browser, and exits a
    /// minute after its last page leaves.
    Browser,
    /// Started for a client that has no page. It opens no browser, runs no
    /// countdown, and exits after its idle period with nothing using it.
    Headless,
}

/// Set to `1` to keep the runtime from opening a browser window.
///
/// A testing option: an integration harness or a person driving the runtime
/// from a script wants the page's URL, not a browser stealing focus on every
/// run. The URL is reported through the console instead.
pub const SKIP_BROWSER_LAUNCH_ENVIRONMENT: &str = "RBCSP_SKIP_BROWSER_LAUNCH";

/// Whether `RBCSP_SKIP_BROWSER_LAUNCH` asks for no browser window.
///
/// Exactly `1`, nothing else: an empty value, `true` or `yes` still opens the
/// browser, so a half-configured environment behaves like the product.
pub fn browser_launch_skipped(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| value == OsStr::new("1"))
}

fn browser_launch_skipped_by_environment() -> bool {
    browser_launch_skipped(std::env::var_os(SKIP_BROWSER_LAUNCH_ENVIRONMENT).as_deref())
}

/// The language tag the process was started in, if the environment states one.
///
/// Consulted only when the user has not chosen a language in the page. The
/// variables are the usual POSIX ones; Windows leaves them unset, which is the
/// documented fall back to en-US rather than a failure.
fn system_locale_tag() -> Option<String> {
    for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(name)
            && !value.trim().is_empty()
        {
            return Some(value);
        }
    }
    None
}

/// Asks the runtime to exit, and says who asked.
///
/// The reason travels with the request because the console has to tell the
/// user WHY their program is closing. "No page returned" and "you pressed
/// exit" look identical from inside a boolean, and only one of them is
/// something the user might not have expected.
#[derive(Clone)]
struct LocalShutdownTrigger {
    requested: watch::Sender<Option<LocalExitReason>>,
}

impl LocalShutdownTrigger {
    fn request(&self, reason: LocalExitReason) {
        // First asker wins. A signal arriving during a presence countdown is
        // the same shutdown, and re-labelling it halfway through would report
        // a reason that did not start it.
        self.requested.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason);
            true
        });
    }

    /// Whether anything has asked yet. Nothing withdraws a request, so once
    /// this is true it stays true for the life of the runtime.
    fn is_requested(&self) -> bool {
        self.requested.borrow().is_some()
    }
}

struct LocalShutdownListener {
    requested: watch::Receiver<Option<LocalExitReason>>,
}

impl LocalShutdownListener {
    async fn wait(&mut self) -> Option<LocalExitReason> {
        if let Some(reason) = *self.requested.borrow_and_update() {
            return Some(reason);
        }
        while self.requested.changed().await.is_ok() {
            if let Some(reason) = *self.requested.borrow_and_update() {
                return Some(reason);
            }
        }
        None
    }
}

fn local_shutdown_channel() -> (LocalShutdownTrigger, LocalShutdownListener) {
    let (requested, receiver) = watch::channel(None);
    (
        LocalShutdownTrigger { requested },
        LocalShutdownListener {
            requested: receiver,
        },
    )
}

/// What the instance route reports, kept by the runtime that owns it.
///
/// Every value is in memory: the route answers while a query holds the
/// operational storage lock and while the prepared snapshot is rebuilding,
/// because a client deciding whether to start a second runtime must not have
/// to wait behind the first one's work.
struct LocalInstanceFacts {
    package_id: String,
    mode: LocalLaunchMode,
    started_at: OffsetDateTime,
    /// Behind a lock only because a test hook replaces the presence route
    /// after the route extension holding this was built; the route must
    /// report the presence route the server actually uses.
    presence: Mutex<Arc<LocalPresenceRoute>>,
    watch: Arc<SharedWatchSocket>,
    shutdown: LocalShutdownTrigger,
}

impl LocalInstanceFacts {
    fn presence(&self) -> Arc<LocalPresenceRoute> {
        self.presence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn replace_presence(&self, presence: Arc<LocalPresenceRoute>) {
        *self
            .presence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = presence;
    }
}

impl LocalInstanceSource for LocalInstanceFacts {
    fn describe(&self, nonce: &SessionNonce) -> LocalInstanceV1 {
        // Read first and handed to the presence reading, so the count
        // reported is the one the due time was computed from.
        let watch_connections = self.watch.audience_connection_count();
        // The page count, the phase and the due time come from one reading
        // under the presence lock. Read separately, a page arriving or the
        // idle rule deciding in between would pair a page with a due time,
        // or a running phase with an exit already decided.
        let reading = self.presence().reading(watch_connections);
        let state = reading.state;
        // Either signal means the exit has been decided: the presence phase
        // for the countdown, the idle rule or an ordered shutdown already
        // sealing the runtime, and the trigger for a request or a signal.
        // The trigger is read after the presence, so an exit decided between
        // the two is reported rather than missed.
        let exiting = state.phase == LocalPresencePhase::Exiting || self.shutdown.is_requested();
        let idle_exit = reading.idle_exit.map(|schedule| LocalInstanceIdleExitV1 {
            after_seconds: schedule.after.as_secs(),
            due_at: schedule.due_at.filter(|_| !exiting).map(wall_clock_millis),
        });
        LocalInstanceV1 {
            package_id: Some(self.package_id.clone()),
            watch_receipts: true,
            contract_version: LOCAL_INSTANCE_CONTRACT_VERSION,
            mode: self.mode,
            lifecycle: if exiting {
                LocalInstanceLifecycleV1::Exiting
            } else {
                LocalInstanceLifecycleV1::Running
            },
            release: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            started_at: self.started_at,
            session_nonce: nonce.as_str().to_owned(),
            pages: state.pages,
            watch_connections: u64::try_from(watch_connections).unwrap_or(u64::MAX),
            idle_exit,
        }
    }
}

/// The UTC time an `Instant` corresponds to, to the millisecond.
///
/// `Instant` is what the idle rule measures with, because the wall clock can
/// jump; a client reads the result as a wall-clock time, so it is translated
/// at the moment it is reported.
fn wall_clock_millis(at: Instant) -> OffsetDateTime {
    let now = Instant::now();
    let wall_now = OffsetDateTime::now_utc();
    let wall = if at >= now {
        wall_now + (at - now)
    } else {
        wall_now - (now - at)
    };
    wall.truncate_to_millisecond()
}

/// Builds the presence route for a launch.
///
/// A browser runtime counts down after its last page leaves; a headless one
/// never counts down and ends through the idle rule instead. Both ask through
/// the same trigger, each naming its own reason.
fn local_presence_route(
    shutdown: &LocalShutdownTrigger,
    console: &Arc<LocalConsole>,
    watch: &Arc<SharedWatchSocket>,
    api_activity: &Arc<LocalApiActivity>,
    headless_idle_exit: Option<Duration>,
    countdown: Duration,
) -> Arc<LocalPresenceRoute> {
    let trigger = shutdown.clone();
    let route = match headless_idle_exit {
        None => LocalPresenceRoute::new(move || trigger.request(LocalExitReason::NoPages)),
        Some(after) => {
            let watch = watch.clone();
            LocalPresenceRoute::new(move || trigger.request(LocalExitReason::Idle))
                .with_headless_idle_exit(
                    after,
                    move || watch.audience_connection_count(),
                    api_activity.clone(),
                )
        }
    };
    let shutdown = shutdown.clone();
    Arc::new(
        route
            .with_shutdown_check(move || shutdown.is_requested())
            .with_countdown(countdown)
            .with_console(console.clone()),
    )
}

pub struct PreparedLocalRuntime {
    upstream_refresh: bool,
    operational: OperationalGate,
    core: LocalRuntimeCore,
    open_runtime: Arc<OpenRuntimeSnapshotRegistry>,
    service_status: Arc<ServiceStatusRegistry>,
    watch: Arc<SharedWatchSocket>,
    watch_route: Arc<LocalWatchRoute>,
    desired_watch: Arc<DesiredWatchCoordinator>,
    instance: Arc<LocalInstanceFacts>,
    api_activity: Arc<LocalApiActivity>,
    /// `Some` on a headless runtime: its idle period.
    headless_idle_exit: Option<Duration>,
    console: Arc<LocalConsole>,
    shutdown_trigger: LocalShutdownTrigger,
    target_refresh_demand: TargetRefreshDemand,
    prepared_serving: Arc<bcsp_application::PreparedServingRegistry>,
    extension: Arc<LocalRouteExtension>,
    nonce: SessionNonce,
    shutdown_requests: LocalShutdownListener,
    mutation_store: Arc<Mutex<PersonalStateStore>>,
    history: Arc<LocalWatchHistorySink>,
}

impl PreparedLocalRuntime {
    /// Opens a browser runtime: the one the user starts with no arguments.
    pub fn open(paths: LocalRuntimePaths) -> Result<Self, LocalRuntimeError> {
        Self::open_with(paths, None)
    }

    /// Opens a headless runtime, which serves no page of its own and exits
    /// after `idle_exit` with no page, no watch connection and no API request.
    pub fn open_headless(
        paths: LocalRuntimePaths,
        idle_exit: LocalHeadlessIdleExit,
    ) -> Result<Self, LocalRuntimeError> {
        Self::open_with(paths, Some(idle_exit.after()))
    }

    /// `headless_idle_exit` is not range-checked here, so the crate's own
    /// tests can use a short period; the public constructors take a
    /// [`LocalHeadlessIdleExit`].
    fn open_with(
        paths: LocalRuntimePaths,
        headless_idle_exit: Option<Duration>,
    ) -> Result<Self, LocalRuntimeError> {
        Self::open_with_core(paths, headless_idle_exit, create_local_runtime_core)
    }

    /// Opens a local runtime with one calendar clock for queries and personal-state compatibility.
    pub fn open_with_clock(
        paths: LocalRuntimePaths,
        clock: fn() -> OffsetDateTime,
    ) -> Result<Self, LocalRuntimeError> {
        Self::open_with_core(paths, None, |policy| {
            crate::policy::create_local_runtime_core_with_clock(policy, clock)
        })
    }

    fn open_with_core(
        paths: LocalRuntimePaths,
        headless_idle_exit: Option<Duration>,
        make_core: impl FnOnce(LocalRefreshPolicyProvider) -> LocalRuntimeCore,
    ) -> Result<Self, LocalRuntimeError> {
        let started_at = OffsetDateTime::now_utc().truncate_to_millisecond();
        let operational = OperationalGate::open(paths)?;
        let database = operational.database();
        // The refresh policy gets its own connection, like the history,
        // mutation, desired-watch and console stores below. Reading it
        // through LocalPrimaryDatabase made the prepared rebuild worker queue
        // behind every route projection holding that mutex, which stretched
        // the window during which prepared requests could not be admitted.
        let policy = LocalRefreshPolicyProvider::open(operational.paths().database())
            .map_err(LocalBootstrapError::PersonalState)?;
        let core = make_core(policy);
        let open_runtime = Arc::new(OpenRuntimeSnapshotRegistry::default());
        let target_refresh_demand = TargetRefreshDemand::default();
        let product_routes =
            create_local_product_routes(database.clone(), core.clone(), open_runtime.clone())
                .with_target_refresh_demand(target_refresh_demand.clone());
        let service_status = product_routes.service_status_registry();
        let prepared_serving = product_routes.prepared_serving_registry();
        let product_routes: Arc<dyn RouteExtension> = Arc::new(product_routes);
        let history_store = PersonalStateStore::open(operational.paths().database())
            .map_err(LocalBootstrapError::PersonalState)?;
        let (watch, history) = create_local_watch_socket_with_history(
            database.clone(),
            history_store,
            core.clone(),
            open_runtime.clone(),
        )?;
        let mutation_store = PersonalStateStore::open(operational.paths().database())
            .map_err(LocalBootstrapError::PersonalState)?;
        // The coordinator gets its own connection. It is written to from the
        // socket maintenance tick as well as from HTTP, and sharing the
        // route's connection would serialize a page's ordinary settings save
        // behind a materialization retry for no reason.
        let desired_store = PersonalStateStore::open(operational.paths().database())
            .map_err(LocalBootstrapError::PersonalState)?;
        let desired_watch = Arc::new(DesiredWatchCoordinator::new(desired_store, watch.clone()));
        // The console speaks the language the user chose in the page, and
        // falls back to the environment the process was started in. Reading
        // it here means the very first line is already in the right language;
        // a settings read that fails is not worth refusing to start over, so
        // it falls back rather than propagating.
        let console_settings = PersonalStateStore::open(operational.paths().database())
            .ok()
            .and_then(|store| store.settings().ok())
            .map(|stored| stored.value.locale_override)
            .unwrap_or_default();
        let console = Arc::new(LocalConsole::new(LocalConsoleLocale::resolve(
            console_settings,
            system_locale_tag().as_deref(),
        )));
        // What the headless idle rule reads: every request under /api/, from
        // the route extension, and every watch connection opening or closing,
        // from the watch route. A browser runtime records too; nothing reads
        // it there.
        let api_activity = Arc::new(LocalApiActivity::default());
        let personal = PersonalSurface::new(
            database,
            mutation_store,
            watch.clone(),
            prepared_serving.clone(),
        )
        .with_clock(*core.clock())
        .with_target_refresh_demand(target_refresh_demand.clone())
        .with_service_status(service_status.clone())
        .with_prepared_admission_wait(LOCAL_PREPARED_ADMISSION_WAIT)
        .with_desired_watch(desired_watch.clone());
        let mutation_store = personal.mutation_store_handle();
        let nonce = SessionNonce::generate();
        let (shutdown_trigger, shutdown_requests) = local_shutdown_channel();
        // Two things can ask this runtime to exit, and they ask the same way:
        // a client's authenticated exit request, and presence -- the last
        // page closing on a browser runtime, the idle rule on a headless one.
        // The trigger only signals intent -- the ordered shutdown below is
        // what actually happens, and no caller may bypass it.
        let presence = local_presence_route(
            &shutdown_trigger,
            &console,
            &watch,
            &api_activity,
            headless_idle_exit,
            LOCAL_IDLE_EXIT_COUNTDOWN,
        );
        let instance = Arc::new(LocalInstanceFacts {
            package_id: operational.paths().package_id(),
            mode: if headless_idle_exit.is_some() {
                LocalLaunchMode::Headless
            } else {
                LocalLaunchMode::Browser
            },
            started_at,
            presence: Mutex::new(presence),
            watch: watch.clone(),
            shutdown: shutdown_trigger.clone(),
        });
        watch.enable_owner_cue_settlement();
        let presence_facts = Arc::downgrade(&instance);
        let watch_route = Arc::new(
            LocalWatchRoute::new(watch.clone(), desired_watch.clone())
                .with_command_receipts()
                .with_presence(move || {
                    presence_facts
                        .upgrade()?
                        .presence()
                        .try_enter_watch_connection()
                })
                .with_console(console.clone())
                .with_api_activity(api_activity.clone()),
        );
        let exit_trigger = shutdown_trigger.clone();
        let instance_source: Arc<dyn LocalInstanceSource> = instance.clone();
        let extension = Arc::new(
            LocalRouteExtension::with_product_routes(
                nonce.clone(),
                Box::new(personal),
                move || exit_trigger.request(LocalExitReason::Requested),
                product_routes,
            )
            .with_instance(instance_source, api_activity.clone()),
        );
        Ok(Self {
            upstream_refresh: true,
            operational,
            core,
            open_runtime,
            service_status,
            watch,
            watch_route,
            desired_watch,
            instance,
            api_activity,
            headless_idle_exit,
            console,
            shutdown_trigger,
            target_refresh_demand,
            prepared_serving,
            extension,
            nonce,
            shutdown_requests,
            mutation_store,
            history,
        })
    }

    pub fn from_executable(executable: impl AsRef<Path>) -> Result<Self, LocalRuntimeError> {
        Self::open(LocalRuntimePaths::from_executable(executable)?)
    }

    pub fn for_current_executable() -> Result<Self, LocalRuntimeError> {
        Self::open(LocalRuntimePaths::for_current_executable()?)
    }

    pub const fn paths(&self) -> &LocalRuntimePaths {
        self.operational.paths()
    }

    pub fn state(&self) -> LocalRuntimeState {
        LocalRuntimeState {
            active_watch_count: u64::try_from(self.watch.total_active_watch_count())
                .unwrap_or(u64::MAX),
        }
    }

    pub const fn operational(&self) -> &OperationalGate {
        &self.operational
    }

    pub fn operational_mut(&mut self) -> &mut OperationalGate {
        &mut self.operational
    }

    pub fn nonce(&self) -> &SessionNonce {
        &self.nonce
    }

    pub fn route_extension(&self) -> Arc<LocalRouteExtension> {
        self.extension.clone()
    }

    pub fn watch_socket(&self) -> Arc<SharedWatchSocket> {
        self.watch.clone()
    }

    pub fn desired_watch(&self) -> Arc<DesiredWatchCoordinator> {
        self.desired_watch.clone()
    }

    pub fn presence(&self) -> Arc<LocalPresenceRoute> {
        self.instance.presence()
    }

    /// How this runtime was started.
    pub fn mode(&self) -> LocalLaunchMode {
        self.instance.mode
    }

    /// When this runtime was opened, in UTC to the millisecond.
    pub fn started_at(&self) -> OffsetDateTime {
        self.instance.started_at
    }

    /// Replaces the idle-exit countdown.
    ///
    /// The product number is [`crate::LOCAL_IDLE_EXIT_COUNTDOWN`], pinned by
    /// its own test. This exists so an integration test can prove the
    /// BEHAVIOUR -- that the last page leaving ends in an ordered shutdown,
    /// and that a page returning cancels it -- without spending a minute of
    /// wall clock proving the clock works. A headless runtime keeps its idle
    /// rule; it never runs the countdown.
    #[must_use]
    pub fn with_presence_countdown(self, countdown: Duration) -> Self {
        self.instance.replace_presence(local_presence_route(
            &self.shutdown_trigger,
            &self.console,
            &self.watch,
            &self.api_activity,
            self.headless_idle_exit,
            countdown,
        ));
        self
    }

    pub fn console(&self) -> Arc<LocalConsole> {
        self.console.clone()
    }

    pub const fn core(&self) -> &LocalRuntimeCore {
        &self.core
    }

    pub fn service_status_for_test(&self) -> Arc<ServiceStatusRegistry> {
        self.service_status.clone()
    }

    pub fn open_runtime(&self) -> Arc<OpenRuntimeSnapshotRegistry> {
        self.open_runtime.clone()
    }

    /// The prepared-serving registry every product route and personal-surface
    /// read binds through. Exposed so a test can drive the publication
    /// barrier the refresh coordinator would otherwise own.
    pub fn prepared_serving_registry(&self) -> Arc<bcsp_application::PreparedServingRegistry> {
        self.prepared_serving.clone()
    }

    /// The dedicated-connection policy reader the routes and the refresh side
    /// share; see [`LocalRefreshPolicyProvider`].
    pub fn refresh_policy_provider(&self) -> LocalRefreshPolicyProvider {
        self.core.refresh_policy_provider().clone()
    }

    /// Serves the prepared database and loopback routes without creating an upstream client.
    #[must_use]
    pub fn without_upstream_refresh(mut self) -> Self {
        self.upstream_refresh = false;
        self
    }

    pub async fn start(self) -> Result<RunningLocalRuntime, LocalRuntimeError> {
        let refresh = if self.upstream_refresh {
            Some(start_local_product_refresh(
                LocalRefreshStorageAccess::new(LocalConnectionInventory {
                    refresh_storage: self.operational.refresh_storage(),
                    database: self.operational.database(),
                    mutation_store: self.mutation_store.clone(),
                    desired_watch: self.desired_watch.clone(),
                    history: self.history.clone(),
                }),
                &self.core,
                LocalProductRefreshResources {
                    watch: self.watch.clone(),
                    open_runtime: self.open_runtime.clone(),
                    service_status: self.service_status.clone(),
                    target_refresh_demand: self.target_refresh_demand.clone(),
                    prepared_serving: self.prepared_serving.clone(),
                },
            )?)
        } else {
            use bcsp_application::CoordinatorStatusSink;
            self.service_status.mark_stopped();
            None
        };
        let extension: Arc<dyn RouteExtension> = self.extension.clone();
        // The local build serves the shared watch socket THROUGH the local
        // route, so a page cannot start or stop a watch by sending a frame
        // and the coordinator learns when the audience changes.
        let socket: Arc<dyn WebSocketExtension> = self.watch_route.clone();
        // Presence is its own route, and only the local build injects it. It
        // counts PAGES, which is a different question from what is being
        // watched: a page that has started nothing still has someone looking
        // at it, and the watch socket cannot see that page at all.
        let presence: Arc<dyn WebSocketExtension> = self.presence();
        let presence_route = SecondaryWebSocketRoute::new(LOCAL_PRESENCE_SOCKET_PATH, presence)?;
        let server = spawn_loopback_server_with_sockets(
            extension,
            socket,
            vec![presence_route],
            self.nonce.clone(),
        )
        .await?;
        Ok(RunningLocalRuntime {
            prepared: self,
            server,
            refresh,
        })
    }
}

pub async fn prepare_and_start_with<T, F, Fut>(
    paths: LocalRuntimePaths,
    start_network: F,
) -> Result<(PreparedLocalRuntime, T), LocalRuntimeError>
where
    F: FnOnce(Arc<dyn RouteExtension>, SessionNonce) -> Fut,
    Fut: Future<Output = Result<T, LocalRuntimeError>>,
{
    let prepared = PreparedLocalRuntime::open(paths)?;
    let extension: Arc<dyn RouteExtension> = prepared.extension.clone();
    let started = start_network(extension, prepared.nonce.clone()).await?;
    Ok((prepared, started))
}

pub struct RunningLocalRuntime {
    prepared: PreparedLocalRuntime,
    server: LoopbackServer,
    refresh: Option<OfficialRefreshRuntime>,
}

impl RunningLocalRuntime {
    pub fn browser_url(&self) -> String {
        self.server.browser_url()
    }

    pub fn origin(&self) -> &str {
        self.server.origin()
    }

    pub fn nonce(&self) -> &SessionNonce {
        self.server.nonce()
    }

    pub const fn prepared(&self) -> &PreparedLocalRuntime {
        &self.prepared
    }

    /// Waits until the authenticated local UI asks this runtime to exit.
    ///
    /// The request only signals intent. Call [`Self::shutdown`] afterwards so
    /// watch transport, the HTTP server, and SQLite are closed in order.
    pub async fn wait_for_local_exit_request(
        &mut self,
    ) -> Result<LocalExitReason, LocalRuntimeError> {
        match self.prepared.shutdown_requests.wait().await {
            Some(reason) => Ok(reason),
            None => Err(LocalRuntimeError::ShutdownRequestChannelClosed),
        }
    }

    pub async fn shutdown(self) -> Result<(), LocalRuntimeError> {
        let Self {
            prepared,
            server,
            refresh,
        } = self;
        let database_path = prepared.paths().database().to_path_buf();
        if let Some(refresh) = refresh {
            refresh.shutdown().await;
        }
        // Sealed first: a countdown that expired while the runtime was
        // already exiting would ask for a second shutdown of something that
        // is halfway through the first.
        prepared.presence().seal();
        prepared.watch.seal_and_stop();
        prepared.watch.flush_dispatch_sink();
        server.shutdown().await?;
        // Drop every runtime-owned operational, policy, history, mutation and
        // route connection before asking SQLite to truncate the WAL. Running
        // the checkpoint through one of those still-live connections can wait
        // for another internal reader until its full busy timeout.
        drop(prepared);
        PersonalStateStore::open(database_path)
            .map_err(LocalBootstrapError::PersonalState)?
            .checkpoint_wal(WalCheckpointMode::Truncate)
            .map_err(LocalBootstrapError::PersonalState)?;
        Ok(())
    }
}

pub async fn run() -> Result<(), LocalRuntimeError> {
    let paths = LocalRuntimePaths::for_current_executable()?;
    match LocalInstanceClaim::acquire(&paths)? {
        LocalInstanceClaim::Primary(lease) => run_primary(paths, lease, None).await,
        LocalInstanceClaim::Secondary(instance) => reuse_existing(instance),
    }
}

/// `headless` is `None` for the browser runtime the user starts, and the idle
/// period for a headless one.
async fn run_primary(
    paths: LocalRuntimePaths,
    mut lease: PrimaryInstanceLease,
    headless: Option<LocalHeadlessIdleExit>,
) -> Result<(), LocalRuntimeError> {
    let prepared = match headless {
        None => PreparedLocalRuntime::open(paths)?,
        Some(idle_exit) => PreparedLocalRuntime::open_headless(paths, idle_exit)?,
    };
    // Installed once the console exists, so the two gate codes reach the user
    // in their own language rather than as a structured English event.
    install_diagnostics(prepared.console());
    let mut running = prepared.start().await?;
    // The browser entry URL contains only the loopback address and port. The session nonce stays in memory.
    running
        .prepared()
        .console()
        .report(&LocalConsoleEvent::Started {
            origin: running.origin().to_owned(),
        });
    let browser_url = running.browser_url();
    if let Err(source) = lease.publish_browser_url(&browser_url) {
        let _ = running.shutdown().await;
        return Err(source.into());
    }
    // A headless runtime has no page for a person to open, so it opens no
    // browser and reports no skipped launch; its client finds it through the
    // instance record and the instance route. The Started line above still
    // prints the origin, as it does for every runtime.
    if running.prepared().mode() == LocalLaunchMode::Browser {
        if browser_launch_skipped_by_environment() {
            running
                .prepared()
                .console()
                .report(&LocalConsoleEvent::BrowserLaunchSkipped { url: browser_url });
        } else if let Err(source) = open::that(&browser_url) {
            let _ = running.shutdown().await;
            return Err(LocalRuntimeError::OpenBrowser {
                url: browser_url,
                source,
            });
        }
    }
    let shutdown_request = wait_for_shutdown_request(&mut running).await;
    let console = running.prepared().console();
    // Only a real request is reported as one. A shutdown that began because
    // the request channel broke is not the user pressing exit, and saying so
    // would be the console inventing a reason -- the error is reported
    // through the exit code instead.
    if let Ok(reason) = shutdown_request {
        // A console signal ends the wait without passing through the trigger.
        // Recording it there is what lets the instance route say EXITING
        // while the refresh side stops; the first reason recorded stays.
        running.prepared().shutdown_trigger.request(reason);
        console.report(&LocalConsoleEvent::Exiting { reason });
    }
    let shutdown = running.shutdown().await;
    if shutdown.is_ok() {
        console.report(&LocalConsoleEvent::Stopped);
    }
    match (shutdown_request, shutdown) {
        (_, Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Ok(())) => Ok(()),
    }
}

#[cfg(not(windows))]
async fn wait_for_shutdown_request(
    running: &mut RunningLocalRuntime,
) -> Result<LocalExitReason, LocalRuntimeError> {
    tokio::select! {
        request = running.wait_for_local_exit_request() => request,
        signal = tokio::signal::ctrl_c() => signal
            .map(|()| LocalExitReason::Signal)
            .map_err(LocalRuntimeError::ShutdownSignal),
    }
}

#[cfg(windows)]
async fn wait_for_shutdown_request(
    running: &mut RunningLocalRuntime,
) -> Result<LocalExitReason, LocalRuntimeError> {
    let mut signals =
        WindowsShutdownSignals::install().map_err(LocalRuntimeError::ShutdownSignal)?;
    tokio::select! {
        request = running.wait_for_local_exit_request() => request,
        () = signals.recv() => Ok(LocalExitReason::Signal),
    }
}

#[cfg(windows)]
struct WindowsShutdownSignals {
    ctrl_c: tokio::signal::windows::CtrlC,
    ctrl_break: tokio::signal::windows::CtrlBreak,
    ctrl_close: tokio::signal::windows::CtrlClose,
    ctrl_logoff: tokio::signal::windows::CtrlLogoff,
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

#[cfg(windows)]
impl WindowsShutdownSignals {
    fn install() -> Result<Self, std::io::Error> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
            ctrl_break: tokio::signal::windows::ctrl_break()?,
            ctrl_close: tokio::signal::windows::ctrl_close()?,
            ctrl_logoff: tokio::signal::windows::ctrl_logoff()?,
            ctrl_shutdown: tokio::signal::windows::ctrl_shutdown()?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.ctrl_c.recv() => {}
            _ = self.ctrl_break.recv() => {}
            _ = self.ctrl_close.recv() => {}
            _ = self.ctrl_logoff.recv() => {}
            _ = self.ctrl_shutdown.recv() => {}
        }
    }
}

/// Installs the diagnostic stream that sits behind the console.
///
/// Quiet by default, and deliberately so: the console above is the product
/// surface, and a second stream repeating every INFO event would bury it. What
/// this carries is what a user should see WITHOUT asking -- a warning or an
/// error from anywhere in the runtime. `RUST_LOG` opens it up for anyone
/// diagnosing a problem.
fn install_diagnostics(console: Arc<LocalConsole>) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, Layer};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let console_layer = crate::LocalConsoleLayer::new(console)
        .with_filter(tracing_subscriber::filter::LevelFilter::INFO);
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(false)
                .compact()
                .with_filter(filter),
        )
        .with(console_layer)
        .try_init();
}

pub fn run_blocking() -> Result<(), LocalRuntimeError> {
    let paths = LocalRuntimePaths::for_current_executable()?;
    match LocalInstanceClaim::acquire(&paths)? {
        LocalInstanceClaim::Secondary(instance) => reuse_existing(instance),
        LocalInstanceClaim::Primary(lease) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(LocalRuntimeError::RuntimeBuild)?
            .block_on(run_primary(paths, lease, None)),
    }
}

/// Runs a headless runtime for the package this executable belongs to, and
/// returns when it has shut down.
///
/// What a client starts in the background when it finds no runtime. No
/// browser is opened and the skipped-launch line is not printed; the console
/// still reports the origin it serves on, as every runtime does, and the
/// client finds the runtime through the instance record, as it finds any
/// other. The runtime exits through the same ordered shutdown as the browser
/// one -- on a client's exit request, a console signal, or `idle_exit` with
/// no page, no watch connection and no API request.
///
/// If another process already owns the package -- a browser runtime, or a
/// headless one a concurrent client started first -- this waits up to five
/// seconds for it to answer `GET /` and returns `Ok(())` without opening a
/// browser or writing to stdout. `Ok(())` says only that the owner answered:
/// it may be one that has already decided to exit and is still serving while
/// it shuts down, so a client decides from what it discovers through the
/// instance route, not from this result. An owner that lets the package go
/// within those five seconds -- one at the end of its shutdown, its server
/// closed and its record not yet removed -- is followed by this runtime,
/// which then takes the package and runs. If the owner neither answers nor
/// lets go in time, the error is [`LocalRuntimeError::Instance`] carrying
/// [`LocalInstanceError::ExistingInstanceUnavailable`].
pub fn run_headless_blocking(idle_exit: LocalHeadlessIdleExit) -> Result<(), LocalRuntimeError> {
    run_headless_for(LocalRuntimePaths::for_current_executable()?, idle_exit)
}

/// [`run_headless_blocking`] for the package `paths` names: what the command
/// line's `serve --headless` runs, for the package of the executable it was
/// given.
pub(crate) fn run_headless_for(
    paths: LocalRuntimePaths,
    idle_exit: LocalHeadlessIdleExit,
) -> Result<(), LocalRuntimeError> {
    run_headless_in(paths, idle_exit, EXISTING_INSTANCE_DISCOVERY_TIMEOUT)
}

fn run_headless_in(
    paths: LocalRuntimePaths,
    idle_exit: LocalHeadlessIdleExit,
    existing_instance_timeout: Duration,
) -> Result<(), LocalRuntimeError> {
    let Some(lease) = claim_for_headless(&paths, existing_instance_timeout)? else {
        return Ok(());
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(LocalRuntimeError::RuntimeBuild)?
        .block_on(run_primary(paths, lease, Some(idle_exit)))
}

/// How often a headless launch that found the package owned looks again.
const HEADLESS_CLAIM_RETRY: Duration = Duration::from_millis(50);

/// The package for a headless runtime: `Some` with the lease when this
/// process takes it, `None` when the process that owns it answers `GET /`.
///
/// An owner that does not answer may be at the end of its shutdown, its
/// server closed while its record is still there; a client that found no
/// answer launched this process because of that moment. So the package is
/// claimed again, as well as the owner asked, until `timeout`: once the
/// owner lets the package go, this process takes it rather than leaving the
/// client without an instance. An owner that neither answers nor lets go in
/// that time is [`LocalInstanceError::ExistingInstanceUnavailable`].
fn claim_for_headless(
    paths: &LocalRuntimePaths,
    timeout: Duration,
) -> Result<Option<PrimaryInstanceLease>, LocalRuntimeError> {
    let started = Instant::now();
    loop {
        match LocalInstanceClaim::acquire(paths)? {
            LocalInstanceClaim::Primary(lease) => return Ok(Some(lease)),
            LocalInstanceClaim::Secondary(instance) => {
                if let Ok(url) = crate::instance::read_browser_url(instance.lock_path()) {
                    #[cfg(unix)]
                    if let Some(lease) =
                        crate::instance::reclaim_foreign(paths, &url, started + timeout)?
                    {
                        return Ok(Some(lease));
                    }
                    if url.is_healthy()
                        && crate::instance::read_browser_url(instance.lock_path())
                            .is_ok_and(|record| record == url)
                    {
                        return Ok(None);
                    }
                }
            }
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return Err(LocalInstanceError::ExistingInstanceUnavailable.into());
        }
        std::thread::sleep(HEADLESS_CLAIM_RETRY.min(timeout - elapsed));
    }
}

fn reuse_existing(instance: ExistingLocalInstance) -> Result<(), LocalRuntimeError> {
    let browser_url = instance.wait_for_healthy_browser_url(EXISTING_INSTANCE_DISCOVERY_TIMEOUT)?;
    if browser_launch_skipped_by_environment() {
        // The secondary instance has no console of its own; it gets one in
        // the language the environment states, which is all a script driving
        // it can have configured. It writes stdout directly: this process is
        // about to exit, and the ordinary console's detached writer thread
        // would not be guaranteed to get the line out first.
        LocalConsole::new(LocalConsoleLocale::resolve(
            Default::default(),
            system_locale_tag().as_deref(),
        ))
        .with_sink(Arc::new(DirectStdoutSink))
        .report(&LocalConsoleEvent::BrowserLaunchSkipped {
            url: browser_url.to_string(),
        });
        return Ok(());
    }
    open::that(browser_url.as_str()).map_err(|source| LocalRuntimeError::OpenBrowser {
        url: browser_url.to_string(),
        source,
    })
}

/// Writes console lines on the calling thread. Only for a process that is
/// exiting anyway, where the detached console writer's "never block the
/// runtime" rule has nothing left to protect.
struct DirectStdoutSink;

impl crate::LocalConsoleSink for DirectStdoutSink {
    fn line(&self, text: &str) {
        println!("{text}");
    }
}

#[derive(Debug, Error)]
pub enum LocalRuntimeError {
    #[error(transparent)]
    Path(#[from] LocalPathError),
    #[error(transparent)]
    Bootstrap(#[from] LocalBootstrapError),
    #[error(transparent)]
    Instance(#[from] LocalInstanceError),
    #[error(transparent)]
    Loopback(#[from] LoopbackServerError),
    #[error("failed to initialize shared watch state")]
    Watch(#[from] bcsp_watch::WatchManagerError),
    #[error("failed to initialize official Rutgers refresh clients")]
    Refresh(#[from] OfficialRefreshRuntimeBuildError),
    #[error("failed to open the local browser URL {url}")]
    OpenBrowser {
        url: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to install or receive the shutdown signal")]
    ShutdownSignal(#[source] std::io::Error),
    #[error("the local UI shutdown request channel closed unexpectedly")]
    ShutdownRequestChannelClosed,
    #[error("failed to initialize the local async runtime")]
    RuntimeBuild(#[source] std::io::Error),
    #[error("failed to checkpoint local SQLite state")]
    Surface(#[from] LocalSurfaceFailure),
    #[error("injected network startup failed")]
    InjectedNetworkStart,
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};

    use bcsp_application::{ExtensionRequest, ExtensionResponse, OutboundSender, RequestMethod};
    use bcsp_contracts::{TraceId, WsClientEnvelope};

    use super::*;
    use crate::{LOCAL_INSTANCE_PATH, LocalPresenceCommandV1};

    #[tokio::test]
    async fn shutdown_request_is_not_lost_when_sent_before_the_waiter_starts() {
        let (trigger, mut listener) = local_shutdown_channel();
        trigger.request(LocalExitReason::Requested);
        assert_eq!(listener.wait().await, Some(LocalExitReason::Requested));
    }

    #[tokio::test]
    async fn the_first_asker_decides_what_the_user_is_told() {
        // A console signal arriving while a presence countdown is already
        // shutting the runtime down is the same shutdown. Reporting the later
        // reason would tell the user something that did not happen.
        let (trigger, mut listener) = local_shutdown_channel();
        trigger.request(LocalExitReason::NoPages);
        trigger.request(LocalExitReason::Signal);
        assert_eq!(listener.wait().await, Some(LocalExitReason::NoPages));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn all_windows_console_shutdown_listeners_can_be_installed() {
        let _signals = WindowsShutdownSignals::install().unwrap();
    }

    #[test]
    fn only_an_exact_one_skips_the_browser_launch() {
        assert!(browser_launch_skipped(Some(OsStr::new("1"))));
        for value in ["", "0", "true", "yes", "01", " 1", "1 "] {
            assert!(
                !browser_launch_skipped(Some(OsStr::new(value))),
                "{value:?}"
            );
        }
        assert!(!browser_launch_skipped(None));
        assert_eq!(SKIP_BROWSER_LAUNCH_ENVIRONMENT, "RBCSP_SKIP_BROWSER_LAUNCH");
    }

    /// An unpacked package: the executable and nothing else.
    fn package() -> (tempfile::TempDir, LocalRuntimePaths) {
        let temp = tempfile::tempdir().expect("temporary package directory");
        let executable = temp.path().join("RBCSP.exe");
        std::fs::write(&executable, b"test executable").expect("test executable");
        let paths = LocalRuntimePaths::from_executable(executable).expect("package paths");
        (temp, paths)
    }

    fn trace(value: u64) -> TraceId {
        format!("00000000-0000-4000-8000-{value:012x}")
            .parse()
            .expect("trace id")
    }

    fn get(routes: &LocalRouteExtension, path: &str) -> ExtensionResponse {
        routes.handle(ExtensionRequest::new(
            RequestMethod::Get,
            path,
            None,
            Vec::new(),
        ))
    }

    fn instance(routes: &LocalRouteExtension) -> LocalInstanceV1 {
        let response = get(routes, LOCAL_INSTANCE_PATH);
        assert_eq!(
            response.status(),
            200,
            "{}",
            String::from_utf8_lossy(response.body())
        );
        let envelope: serde_json::Value =
            serde_json::from_slice(response.body()).expect("instance JSON");
        assert_eq!(envelope["protocolVersion"], 1);
        serde_json::from_value(envelope["data"].clone()).expect("instance contract")
    }

    fn requested_exit(prepared: &PreparedLocalRuntime) -> Option<LocalExitReason> {
        *prepared.shutdown_trigger.requested.borrow()
    }

    #[test]
    fn a_headless_runtime_ends_idle_through_the_ordered_shutdown_trigger() {
        let (_temp, paths) = package();
        let prepared =
            PreparedLocalRuntime::open_with(paths, Some(Duration::from_millis(300))).unwrap();
        assert_eq!(prepared.mode(), LocalLaunchMode::Headless);
        let presence = prepared.presence();
        let routes = prepared.route_extension();
        presence.tick();

        // A client asking anything under /api/ -- the instance route
        // included -- is using the runtime, for twice the idle period.
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(150));
            assert_eq!(get(&routes, LOCAL_INSTANCE_PATH).status(), 200);
            presence.tick();
        }
        assert_eq!(requested_exit(&prepared), None);

        // Loading the page shell is not: the page itself would register.
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(150));
            let _ = get(&routes, "/");
            presence.tick();
        }
        assert_eq!(requested_exit(&prepared), Some(LocalExitReason::Idle));
        let report = instance(&routes);
        assert_eq!(report.lifecycle, LocalInstanceLifecycleV1::Exiting);
        assert_eq!(report.idle_exit.map(|idle| idle.due_at), Some(None));
    }

    #[test]
    fn a_browser_runtime_reports_itself_without_an_idle_exit() {
        let (_temp, paths) = package();
        let before = OffsetDateTime::now_utc() - Duration::from_millis(1);
        let prepared = PreparedLocalRuntime::open(paths).unwrap();
        assert_eq!(prepared.mode(), LocalLaunchMode::Browser);
        let report = instance(&prepared.route_extension());
        assert_eq!(
            report,
            LocalInstanceV1 {
                package_id: Some(prepared.paths().package_id()),
                watch_receipts: true,
                contract_version: 1,
                mode: LocalLaunchMode::Browser,
                lifecycle: LocalInstanceLifecycleV1::Running,
                release: env!("CARGO_PKG_VERSION").to_owned(),
                pid: std::process::id(),
                started_at: prepared.started_at(),
                session_nonce: prepared.nonce().as_str().to_owned(),
                pages: 0,
                watch_connections: 0,
                idle_exit: None,
            }
        );
        assert!(report.started_at >= before && report.started_at <= OffsetDateTime::now_utc());

        // The exit route's request is what the instance route reports next.
        let exit = prepared.route_extension().handle(ExtensionRequest::new(
            RequestMethod::Post,
            "/api/v1/local/exit",
            None,
            Vec::new(),
        ));
        assert_eq!(exit.status(), 204);
        assert_eq!(requested_exit(&prepared), Some(LocalExitReason::Requested));
        assert_eq!(
            instance(&prepared.route_extension()).lifecycle,
            LocalInstanceLifecycleV1::Exiting
        );
    }

    #[test]
    fn the_instance_route_reads_the_presence_route_the_runtime_serves() {
        // The countdown hook replaces the presence route after the route
        // extension was built. The route must report the replacement: its
        // page, and the exit its short countdown asks for.
        let (_temp, paths) = package();
        let prepared = PreparedLocalRuntime::open(paths)
            .unwrap()
            .with_presence_countdown(Duration::from_millis(50));
        let presence = prepared.presence();
        let (outbound, _inbound) = OutboundSender::unbounded_pair();
        assert!(presence.connect(trace(1), outbound));
        presence.receive_text(
            trace(1),
            &serde_json::to_string(&WsClientEnvelope::new(
                trace(2),
                LocalPresenceCommandV1::Hello { tab_id: trace(3) },
            ))
            .expect("hello frame"),
        );
        assert_eq!(instance(&prepared.route_extension()).pages, 1);

        presence.disconnect(trace(1));
        std::thread::sleep(Duration::from_millis(150));
        presence.tick();
        assert_eq!(requested_exit(&prepared), Some(LocalExitReason::NoPages));
        let report = instance(&prepared.route_extension());
        assert_eq!(report.pages, 0);
        assert_eq!(report.lifecycle, LocalInstanceLifecycleV1::Exiting);

        // And a headless runtime keeps its idle rule through the same hook.
        let (_temp, paths) = package();
        let prepared = PreparedLocalRuntime::open_with(paths, Some(Duration::from_secs(5)))
            .unwrap()
            .with_presence_countdown(Duration::from_secs(30));
        let report = instance(&prepared.route_extension());
        assert_eq!(report.mode, LocalLaunchMode::Headless);
        assert_eq!(report.idle_exit.map(|idle| idle.after_seconds), Some(5));
    }

    #[test]
    fn browser_countdown_restarts_in_full_after_the_last_watch_disconnects() {
        let (_temp, paths) = package();
        let prepared = PreparedLocalRuntime::open(paths)
            .unwrap()
            .with_presence_countdown(Duration::from_secs(60));
        let route = &prepared.watch_route;
        let presence = prepared.presence();
        let (sender, _rx) = OutboundSender::unbounded_pair();
        assert!(route.connect(trace(1), sender));
        route.disconnect(trace(1));
        assert_eq!(presence.state().phase, LocalPresencePhase::Running);
        let (sender, _rx) = OutboundSender::unbounded_pair();
        assert!(presence.connect(trace(2), sender));
        presence.receive_text(
            trace(2),
            &serde_json::to_string(&WsClientEnvelope::new(
                trace(3),
                LocalPresenceCommandV1::Hello { tab_id: trace(4) },
            ))
            .unwrap(),
        );
        let (sender, _rx) = OutboundSender::unbounded_pair();
        assert!(route.connect(trace(5), sender));
        presence.disconnect(trace(2));
        assert_eq!(presence.state().phase, LocalPresencePhase::Running);
        route.disconnect(trace(5));
        let LocalPresencePhase::CountingDown { due_at: first, .. } = presence.state().phase else {
            panic!("expected countdown")
        };
        let (sender, _rx) = OutboundSender::unbounded_pair();
        assert!(route.connect(trace(6), sender));
        assert_eq!(presence.state().phase, LocalPresencePhase::Running);
        let left = Instant::now();
        route.disconnect(trace(6));
        let LocalPresencePhase::CountingDown { due_at, .. } = presence.state().phase else {
            panic!("expected restarted countdown")
        };
        assert!(due_at > first && due_at >= left + Duration::from_secs(60));
    }

    #[test]
    fn a_shutdown_request_refuses_a_watch_before_transport_attachment() {
        let (_dir, paths) = package();
        let prepared = PreparedLocalRuntime::open(paths).unwrap();
        prepared
            .shutdown_trigger
            .request(LocalExitReason::Requested);
        let (out, _rx) = OutboundSender::unbounded_pair();
        assert!(!prepared.watch_route.connect(trace(44), out));
        assert_eq!(prepared.watch.audience_connection_count(), 0);
    }

    #[test]
    fn a_headless_launch_defers_to_a_runtime_that_answers() {
        let (_temp, paths) = package();
        let LocalInstanceClaim::Primary(mut lease) = LocalInstanceClaim::acquire(&paths).unwrap()
        else {
            panic!("the first claim must own the package");
        };
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let responder = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = [0_u8; 512];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        lease
            .publish_browser_url(&format!("http://127.0.0.1:{port}/"))
            .unwrap();

        run_headless_in(
            paths.clone(),
            LocalHeadlessIdleExit::default(),
            Duration::from_secs(2),
        )
        .expect("a runtime that answers is what the client needed");
        responder.join().unwrap();
        assert!(
            !paths.database().exists(),
            "a deferring launch must not open the package's database"
        );
    }

    #[test]
    fn a_headless_launch_fails_when_the_existing_runtime_never_answers() {
        let (_temp, paths) = package();
        let LocalInstanceClaim::Primary(mut lease) = LocalInstanceClaim::acquire(&paths).unwrap()
        else {
            panic!("the first claim must own the package");
        };
        // A port nothing listens on any more.
        let port = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        lease
            .publish_browser_url(&format!("http://127.0.0.1:{port}/"))
            .unwrap();

        let result = run_headless_in(
            paths.clone(),
            LocalHeadlessIdleExit::default(),
            Duration::from_millis(300),
        );
        assert!(
            matches!(
                result,
                Err(LocalRuntimeError::Instance(
                    LocalInstanceError::ExistingInstanceUnavailable
                ))
            ),
            "{result:?}"
        );
        assert!(!paths.database().exists());
    }

    #[test]
    fn a_headless_launch_takes_the_package_its_owner_lets_go_while_it_waits() {
        // The owner is at the end of its shutdown: its server has closed,
        // so its record names a port where nothing answers, and it lets the
        // package go a moment later.
        let (_temp, paths) = package();
        let LocalInstanceClaim::Primary(mut lease) = LocalInstanceClaim::acquire(&paths).unwrap()
        else {
            panic!("the first claim must own the package");
        };
        let port = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        lease
            .publish_browser_url(&format!("http://127.0.0.1:{port}/"))
            .unwrap();
        let owner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(lease);
        });

        let started = Instant::now();
        let claimed = claim_for_headless(&paths, Duration::from_secs(5))
            .expect("an owner that lets go is no error");
        owner.join().unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "{:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "taken as soon as it was let go, not at the end of the wait"
        );
        let lease = claimed.expect("this process owns the package now");
        assert!(
            !paths.database().exists(),
            "taking the package opens nothing by itself"
        );
        drop(lease);
        assert!(
            matches!(
                LocalInstanceClaim::acquire(&paths).unwrap(),
                LocalInstanceClaim::Primary(_)
            ),
            "and lets it go again when dropped"
        );
    }

    /// The idle period of the headless runtimes below, and how often their
    /// maintenance tick is driven by hand. A tick every 200ms is close to
    /// the host's 250ms, and 500ms leaves room for a loaded test machine.
    const IDLE: Duration = Duration::from_millis(500);
    const TICK: Duration = Duration::from_millis(200);

    fn headless(paths: LocalRuntimePaths) -> PreparedLocalRuntime {
        PreparedLocalRuntime::open_with(paths, Some(IDLE)).unwrap()
    }

    /// Drives the maintenance tick `ticks` times, a tick interval apart.
    fn tick_for(presence: &LocalPresenceRoute, ticks: u32) {
        for _ in 0..ticks {
            std::thread::sleep(TICK);
            presence.tick();
        }
    }

    fn hello(presence: &LocalPresenceRoute, connection: u64, tab: u64) {
        presence.receive_text(
            trace(connection),
            &serde_json::to_string(&WsClientEnvelope::new(
                trace(9_000 + connection),
                LocalPresenceCommandV1::Hello { tab_id: trace(tab) },
            ))
            .expect("hello frame"),
        );
    }

    /// Holds a mutex on a helper thread until dropped.
    struct HeldMutex {
        release: Option<std::sync::mpsc::Sender<()>>,
        holder: Option<std::thread::JoinHandle<()>>,
    }

    impl HeldMutex {
        fn hold<T: Send + 'static>(mutex: Arc<Mutex<T>>) -> Self {
            let (held, held_rx) = std::sync::mpsc::channel();
            let (release, release_rx) = std::sync::mpsc::channel::<()>();
            let holder = std::thread::spawn(move || {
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
                holder: Some(holder),
            }
        }
    }

    impl Drop for HeldMutex {
        fn drop(&mut self) {
            drop(self.release.take());
            if let Some(holder) = self.holder.take() {
                let _ = holder.join();
            }
        }
    }

    #[test]
    fn a_request_still_being_answered_holds_a_headless_runtime_open() {
        let (_temp, paths) = package();
        let prepared = headless(paths);
        let presence = prepared.presence();
        let routes = prepared.route_extension();
        presence.tick();

        // The bootstrap read queues behind the operational storage lock for
        // three idle periods. It arrived once; it is still being answered.
        let held = HeldMutex::hold(prepared.operational().database());
        let request = std::thread::spawn({
            let routes = routes.clone();
            move || get(&routes, "/api/v1/local/bootstrap").status()
        });
        tick_for(&presence, 8);
        assert!(
            !request.is_finished(),
            "the bootstrap read must still be waiting for the storage lock"
        );
        assert_eq!(
            requested_exit(&prepared),
            None,
            "a request still being answered is a client using the runtime"
        );

        drop(held);
        assert_eq!(request.join().unwrap(), 200);
        // The idle period runs from the answer, not from the arrival.
        presence.tick();
        assert_eq!(requested_exit(&prepared), None);
        tick_for(&presence, 4);
        assert_eq!(requested_exit(&prepared), Some(LocalExitReason::Idle));
    }

    #[test]
    fn a_product_query_postpones_a_headless_idle_exit() {
        let (_temp, paths) = package();
        let prepared = headless(paths);
        let presence = prepared.presence();
        let routes = prepared.route_extension();
        presence.tick();

        // A client that only queries, through the shared product routes
        // rather than the local ones, is using the runtime.
        for _ in 0..8 {
            std::thread::sleep(TICK);
            assert_eq!(get(&routes, "/api/v1/query/filter-schema").status(), 200);
            presence.tick();
        }
        assert_eq!(requested_exit(&prepared), None);

        tick_for(&presence, 4);
        assert_eq!(requested_exit(&prepared), Some(LocalExitReason::Idle));
    }

    #[test]
    fn a_watch_connection_holds_a_headless_runtime_open_with_no_due_time() {
        let (_temp, paths) = package();
        let prepared = headless(paths);
        let presence = prepared.presence();
        let routes = prepared.route_extension();
        presence.tick();

        // Attached through the watch route the server serves, then left
        // alone for three idle periods with no request at all: only the
        // connection count the idle rule reads keeps the runtime.
        let (outbound, _inbound) = OutboundSender::unbounded_pair();
        assert!(prepared.watch_route.connect(trace(10), outbound));
        tick_for(&presence, 8);
        assert_eq!(requested_exit(&prepared), None);
        let report = instance(&routes);
        assert_eq!(report.watch_connections, 1);
        assert_eq!(
            report.idle_exit.map(|idle| idle.due_at),
            Some(None),
            "nothing is due while a watch connection is attached"
        );

        prepared.watch_route.disconnect(trace(10));
        tick_for(&presence, 4);
        assert_eq!(requested_exit(&prepared), Some(LocalExitReason::Idle));
    }

    #[test]
    fn a_watch_connection_between_two_ticks_still_restarts_the_idle_period() {
        let (_temp, paths) = package();
        let prepared = headless(paths);
        let presence = prepared.presence();
        presence.tick();

        // Past the idle period with no tick to act on it; then a watch
        // connection opens and closes before the next tick can count it.
        std::thread::sleep(IDLE + TICK);
        let (outbound, _inbound) = OutboundSender::unbounded_pair();
        assert!(prepared.watch_route.connect(trace(10), outbound));
        prepared.watch_route.disconnect(trace(10));
        presence.tick();
        assert_eq!(
            requested_exit(&prepared),
            None,
            "the idle period starts again when the connection left"
        );

        tick_for(&presence, 4);
        assert_eq!(requested_exit(&prepared), Some(LocalExitReason::Idle));
    }

    #[test]
    fn the_instance_route_reads_pages_and_the_due_time_together() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // Pages come and go as fast as a thread can register and close them
        // while the instance route is asked. Every answer must be one moment:
        // a page and a due time never appear together, and an empty runtime
        // always has one.
        let (_temp, paths) = package();
        let prepared =
            PreparedLocalRuntime::open_with(paths, Some(Duration::from_secs(600))).unwrap();
        let presence = prepared.presence();
        let routes = prepared.route_extension();
        let stop = Arc::new(AtomicBool::new(false));
        let pages = std::thread::spawn({
            let presence = presence.clone();
            let stop = stop.clone();
            move || {
                let mut connection = 100;
                while !stop.load(Ordering::Relaxed) {
                    connection += 1;
                    let (outbound, _inbound) = OutboundSender::unbounded_pair();
                    assert!(presence.connect(trace(connection), outbound));
                    hello(&presence, connection, connection);
                    presence.disconnect(trace(connection));
                }
                connection - 100
            }
        });
        for _ in 0..2_000 {
            let report = instance(&routes);
            assert_eq!(report.lifecycle, LocalInstanceLifecycleV1::Running);
            let due_at = report
                .idle_exit
                .expect("a headless runtime has an idle exit")
                .due_at;
            assert_eq!(report.pages > 0, due_at.is_none(), "{report:?}");
        }
        stop.store(true, Ordering::Relaxed);
        assert!(pages.join().unwrap() > 0, "pages came and went meanwhile");
    }
}
