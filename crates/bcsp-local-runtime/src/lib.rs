//! Windows-local runtime adapter boundary.

#![forbid(unsafe_code)]
#![deny(warnings)]

mod bootstrap;
mod cli;
mod console;
mod desired;
mod diagnostic;
mod extension;
mod history;
mod instance;
mod lifecycle;
mod package_id;
mod path;
mod personal;
mod policy;
mod presence;
mod product;
mod watch;

pub use bootstrap::{
    LocalBootstrapError, LocalPrimaryDatabase, LocalRuntimeState, OperationalGate,
};
pub use cli::{CliPackage, run_cli, run_cli_with, run_cli_with_cancellation};
pub use console::{
    LocalConsole, LocalConsoleEvent, LocalConsoleLayer, LocalConsoleLocale, LocalConsoleSink,
    LocalExitReason,
};
pub use desired::{
    DESIRED_WATCH_ABSENT_COMMITTED_NUMBER, DESIRED_WATCH_MATERIALIZE_BACKOFF,
    DESIRED_WATCH_REVALIDATE_INTERVAL, DesiredWatchBatchCommittedV1, DesiredWatchBatchItemV1,
    DesiredWatchBatchMutationResultV1, DesiredWatchBatchMutationV1, DesiredWatchCommittedV1,
    DesiredWatchCoordinator, DesiredWatchCoordinatorError, DesiredWatchEntryV1,
    DesiredWatchFailureClassV1, DesiredWatchFailureReasonV1, DesiredWatchFailureV1,
    DesiredWatchMaterializedV1, DesiredWatchMutationResultV1, DesiredWatchMutationV1,
    DesiredWatchOutcomeV1, DesiredWatchOwner, DesiredWatchStateV1, LOCAL_DESIRED_WATCH_BATCH_PATH,
    LOCAL_DESIRED_WATCH_BATCH_RESPONSE_BUDGET_BYTES, LOCAL_DESIRED_WATCH_CONTRACT_VERSION,
    LOCAL_DESIRED_WATCH_PATH, LOCAL_DESIRED_WATCH_RESPONSE_BUDGET_BYTES,
};
pub use diagnostic::StartupFailureReport;
pub use extension::{
    LOCAL_INSTANCE_CONTRACT_VERSION, LOCAL_INSTANCE_PATH, LocalApiErrorCode,
    LocalInstanceIdleExitV1, LocalInstanceLifecycleV1, LocalInstanceV1, LocalRouteExtension,
    LocalSurfaceFailure, LocalSurfaceOutcome, LocalSurfaceState,
};
pub use instance::{
    ExistingLocalInstance, LOCAL_INSTANCE_LOCK_FILE_NAME, LocalInstanceClaim, LocalInstanceError,
    LoopbackBrowserUrl, PrimaryInstanceLease,
};
pub use lifecycle::{
    LocalLaunchMode, LocalRuntimeError, PreparedLocalRuntime, RunningLocalRuntime,
    SKIP_BROWSER_LAUNCH_ENVIRONMENT, browser_launch_skipped, prepare_and_start_with, run,
    run_blocking, run_headless_blocking,
};
pub use path::{
    LOCAL_DATA_DIRECTORY_NAME, LOCAL_DATABASE_FILE_NAME, LocalPathError, LocalRuntimePaths,
};
pub use personal::PersonalSurface;
pub use policy::{LocalRefreshPolicyProvider, LocalRuntimeCore, create_local_runtime_core};
pub use presence::{
    LOCAL_HEADLESS_IDLE_EXIT_DEFAULT, LOCAL_HEADLESS_IDLE_EXIT_MAX, LOCAL_HEADLESS_IDLE_EXIT_MIN,
    LOCAL_IDLE_EXIT_COUNTDOWN, LOCAL_PRESENCE_HELLO_DEADLINE, LocalHeadlessIdleExit,
    LocalHeadlessIdleExitError, LocalPresenceCommandV1, LocalPresenceEventV1, LocalPresencePhase,
    LocalPresenceRoute, LocalPresenceStateV1,
};
pub use product::LOCAL_PREPARED_ADMISSION_WAIT;
pub use watch::{
    LOCAL_MAX_ACTIVE_WATCHES, LOCAL_PRESENCE_SOCKET_PATH, LocalWatchRoute,
    create_local_watch_socket,
};
