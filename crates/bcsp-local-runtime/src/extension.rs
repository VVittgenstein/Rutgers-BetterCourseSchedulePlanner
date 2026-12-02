use std::sync::Arc;

use bcsp_application::{
    ExtensionRequest, ExtensionResponse, RequestMethod, RouteExtension, SessionNonce,
};
use bcsp_contracts::{
    ApiErrorDetail, HttpSuccessEnvelope, StableErrorCode, StableErrorCodeSet, SystemTraceIdSource,
    TraceIdSource, TypedApiErrorBody, TypedApiErrorEnvelope,
};
use include_dir::{Dir, include_dir};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::OffsetDateTime;

use crate::LocalLaunchMode;
use crate::presence::LocalApiActivity;

static WEB_ASSETS: Dir<'_> = include_dir!("$OUT_DIR/web-assets");
static RUNTIME_TEXT: &[u8] = include_bytes!("../assets/shell/runtime.txt");

/// Frozen path of the instance route.
pub const LOCAL_INSTANCE_PATH: &str = "/api/v1/local/instance";

/// The instance route's own contract version, inside the HTTP envelope.
pub const LOCAL_INSTANCE_CONTRACT_VERSION: u16 = 1;

/// What `GET /api/v1/local/instance` answers.
///
/// The route a client asks before anything else: which runtime this is, how
/// it was started, whether it is on its way out, and what is attached to it.
/// Admission is the same as the bootstrap read -- the exact Host and nothing
/// more -- and so is what it exposes: the bootstrap read also answers with
/// the session nonce. Unlike the bootstrap read it binds no prepared snapshot
/// and reads no database; every field comes from memory.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalInstanceV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_id: Option<String>,
    /// Supports private readiness and decision frames for episode commands.
    #[serde(default)]
    pub watch_receipts: bool,
    pub contract_version: u16,
    pub mode: LocalLaunchMode,
    pub lifecycle: LocalInstanceLifecycleV1,
    /// The runtime's package version.
    pub release: String,
    pub pid: u32,
    /// When the runtime was opened, in UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    pub session_nonce: String,
    /// Pages registered on the presence route.
    pub pages: u64,
    /// Connections on the watch socket, the audience physical watches serve.
    pub watch_connections: u64,
    /// `None` on a browser runtime, which has no idle exit.
    pub idle_exit: Option<LocalInstanceIdleExitV1>,
}

/// Whether the runtime has decided to exit.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LocalInstanceLifecycleV1 {
    Running,
    /// An exit has been asked for, by a client, a signal, the countdown or
    /// the idle rule. Nothing withdraws it: the runtime is shutting down and
    /// a client should wait for its record to disappear.
    Exiting,
}

/// A headless runtime's idle exit.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalInstanceIdleExitV1 {
    /// The idle period, in whole seconds; a headless runtime accepts no other.
    pub after_seconds: u64,
    /// The earliest time the runtime exits, in UTC: the idle period after
    /// the later of the last page or watch connection and the latest API
    /// request. Anything attaching, a request arriving, and a request still
    /// being answered each move it later. The request that asked counts as a
    /// request, so on a runtime with nothing attached this is the idle period
    /// from now. `None` while a page or a watch connection is attached, and
    /// once the runtime is exiting.
    #[serde(with = "time::serde::rfc3339::option")]
    pub due_at: Option<OffsetDateTime>,
}

/// What the instance route reports, supplied by the runtime that owns it.
pub(crate) trait LocalInstanceSource: Send + Sync + 'static {
    fn describe(&self, nonce: &SessionNonce) -> LocalInstanceV1;
}

/// A response whose status the surface chose.
///
/// Most local routes answer 200 or fail, and `Result<Vec<u8>, _>` says that
/// exactly. The desired-watch write does not fit: its refusals are business
/// answers with a body worth reading, not transport errors, and which status
/// each one earns is part of the contract rather than an error mapping.
pub struct LocalSurfaceOutcome {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait LocalSurfaceState: Send + Sync + 'static {
    fn bootstrap(&self, nonce: &SessionNonce) -> Result<Vec<u8>, LocalSurfaceFailure>;
    /// The desired-watch authority read.
    fn desired_watch(&self) -> Result<Vec<u8>, LocalSurfaceFailure>;
    /// One desired-watch compare-and-swap.
    fn put_desired_watch(&self, body: &[u8]) -> Result<LocalSurfaceOutcome, LocalSurfaceFailure>;
    /// One atomic multi-Section desired-watch gesture.
    fn put_desired_watch_batch(
        &self,
        body: &[u8],
    ) -> Result<LocalSurfaceOutcome, LocalSurfaceFailure>;
    /// Returns the revision allocated by each transaction alongside the live state.
    /// Conditional release must still identify its own write if a later edit
    /// reaches the same row before the authority constructs its response.
    fn put_desired_watch_original(
        &self,
        _body: &[u8],
        _batch: bool,
    ) -> Result<LocalSurfaceOutcome, LocalSurfaceFailure> {
        Err(LocalSurfaceFailure {
            status: 405,
            code: LocalApiErrorCode::MethodNotAllowed,
            current_revision: None,
        })
    }
    fn settings(&self) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn put_settings(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn selection(&self) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn put_selection(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn history(&self) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn current_filters(&self) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn put_current_filters(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn saved_views(&self) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn create_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn apply_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn rename_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn update_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn duplicate_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn delete_saved_view(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn delete_all_saved_views(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn reset_current_filters(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn prepare_local_user_data_reset(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn confirm_local_user_data_reset(&self, body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure>;
    fn pull_term(&self, _body: &[u8]) -> Result<Vec<u8>, LocalSurfaceFailure> {
        Err(LocalSurfaceFailure::bad_request(
            LocalApiErrorCode::MethodNotAllowed,
        ))
    }
    fn checkpoint_wal(&self) -> Result<(), LocalSurfaceFailure>;
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LocalApiErrorCode {
    MalformedRequest,
    UnsupportedProtocolVersion,
    MethodNotAllowed,
    SettingsRevisionConflict,
    UserStateRevisionConflict,
    CurrentFiltersRevisionConflict,
    SavedViewRevisionConflict,
    SavedViewNotFound,
    SavedViewNameConflict,
    InvalidSavedView,
    SavedViewIncompatible,
    StorageFull,
    ResetConfirmationRequired,
    ResetConfirmationInvalid,
    ResetConfirmationExpired,
    /// A Full Reset cleared the rows but could not stop every physical watch
    /// it had to. Retryable: the process keeps finishing the teardown, and
    /// the caller asks again rather than being told the reset is done.
    ResetIncomplete,
    InvalidLocalState,
    TermOutOfRange,
    TermNotPublished,
    /// Local storage is momentarily unavailable -- another writer holds the
    /// database. Retryable, and deliberately not an internal error: nothing
    /// is wrong, and a caller that retries succeeds.
    StorageBusy,
    InternalError,
}

impl LocalApiErrorCode {
    pub const ALL: &'static [Self] = &[
        Self::MalformedRequest,
        Self::UnsupportedProtocolVersion,
        Self::MethodNotAllowed,
        Self::SettingsRevisionConflict,
        Self::UserStateRevisionConflict,
        Self::CurrentFiltersRevisionConflict,
        Self::SavedViewRevisionConflict,
        Self::SavedViewNotFound,
        Self::SavedViewNameConflict,
        Self::InvalidSavedView,
        Self::SavedViewIncompatible,
        Self::StorageFull,
        Self::ResetConfirmationRequired,
        Self::ResetConfirmationInvalid,
        Self::ResetConfirmationExpired,
        Self::ResetIncomplete,
        Self::InvalidLocalState,
        Self::TermOutOfRange,
        Self::TermNotPublished,
        Self::StorageBusy,
        Self::InternalError,
    ];

    pub const fn message_key(self) -> &'static str {
        match self {
            Self::MalformedRequest => "error.malformed_request",
            Self::UnsupportedProtocolVersion => "error.unsupported_protocol_version",
            Self::MethodNotAllowed => "local.error.method_not_allowed",
            Self::SettingsRevisionConflict => "local.error.settings_revision_conflict",
            Self::UserStateRevisionConflict => "local.error.user_state_revision_conflict",
            Self::CurrentFiltersRevisionConflict => "local.error.current_filters_revision_conflict",
            Self::SavedViewRevisionConflict => "local.error.saved_view_revision_conflict",
            Self::SavedViewNotFound => "local.error.saved_view_not_found",
            Self::SavedViewNameConflict => "local.error.saved_view_name_conflict",
            Self::InvalidSavedView => "local.error.invalid_saved_view",
            Self::SavedViewIncompatible => "local.error.saved_view_incompatible",
            Self::StorageFull => "local.error.storage_full",
            Self::ResetConfirmationRequired => "local.error.reset_confirmation_required",
            Self::ResetConfirmationInvalid => "local.error.reset_confirmation_invalid",
            Self::ResetConfirmationExpired => "local.error.reset_confirmation_expired",
            Self::ResetIncomplete => "local.error.reset_incomplete",
            Self::InvalidLocalState => "local.error.invalid_state",
            Self::TermOutOfRange => "local.error.term_out_of_range",
            Self::TermNotPublished => "local.error.term_not_published",
            Self::StorageBusy => "local.error.storage_busy",
            Self::InternalError => "error.internal",
        }
    }

    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::MalformedRequest => "MALFORMED_REQUEST",
            Self::UnsupportedProtocolVersion => "UNSUPPORTED_PROTOCOL_VERSION",
            Self::MethodNotAllowed => "METHOD_NOT_ALLOWED",
            Self::SettingsRevisionConflict => "SETTINGS_REVISION_CONFLICT",
            Self::UserStateRevisionConflict => "USER_STATE_REVISION_CONFLICT",
            Self::CurrentFiltersRevisionConflict => "CURRENT_FILTERS_REVISION_CONFLICT",
            Self::SavedViewRevisionConflict => "SAVED_VIEW_REVISION_CONFLICT",
            Self::SavedViewNotFound => "SAVED_VIEW_NOT_FOUND",
            Self::SavedViewNameConflict => "SAVED_VIEW_NAME_CONFLICT",
            Self::InvalidSavedView => "INVALID_SAVED_VIEW",
            Self::SavedViewIncompatible => "SAVED_VIEW_INCOMPATIBLE",
            Self::StorageFull => "STORAGE_FULL",
            Self::ResetConfirmationRequired => "RESET_CONFIRMATION_REQUIRED",
            Self::ResetConfirmationInvalid => "RESET_CONFIRMATION_INVALID",
            Self::ResetConfirmationExpired => "RESET_CONFIRMATION_EXPIRED",
            Self::ResetIncomplete => "RESET_INCOMPLETE",
            Self::InvalidLocalState => "INVALID_LOCAL_STATE",
            Self::TermOutOfRange => "TERM_OUT_OF_RANGE",
            Self::TermNotPublished => "TERM_NOT_PUBLISHED",
            Self::StorageBusy => "STORAGE_BUSY",
            Self::InternalError => "INTERNAL_ERROR",
        }
    }
}

impl StableErrorCode for LocalApiErrorCode {
    fn message_key(self) -> &'static str {
        Self::message_key(self)
    }

    fn wire_name(self) -> &'static str {
        Self::wire_name(self)
    }
}

impl StableErrorCodeSet for LocalApiErrorCode {
    fn all() -> &'static [Self] {
        Self::ALL
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("local surface failed with HTTP {status}: {code:?}")]
pub struct LocalSurfaceFailure {
    status: u16,
    code: LocalApiErrorCode,
    current_revision: Option<u64>,
}

impl LocalSurfaceFailure {
    pub const fn bad_request(code: LocalApiErrorCode) -> Self {
        Self {
            status: 400,
            code,
            current_revision: None,
        }
    }

    pub const fn conflict(code: LocalApiErrorCode) -> Self {
        Self {
            status: 409,
            code,
            current_revision: None,
        }
    }

    pub const fn revision_conflict(code: LocalApiErrorCode, current_revision: u64) -> Self {
        Self {
            status: 409,
            code,
            current_revision: Some(current_revision),
        }
    }

    pub const fn not_found(code: LocalApiErrorCode) -> Self {
        Self {
            status: 404,
            code,
            current_revision: None,
        }
    }

    pub const fn unprocessable(code: LocalApiErrorCode) -> Self {
        Self {
            status: 422,
            code,
            current_revision: None,
        }
    }

    pub const fn insufficient_storage(code: LocalApiErrorCode) -> Self {
        Self {
            status: 507,
            code,
            current_revision: None,
        }
    }

    pub const fn service_unavailable(code: LocalApiErrorCode) -> Self {
        Self {
            status: 503,
            code,
            current_revision: None,
        }
    }

    pub const fn internal(code: LocalApiErrorCode) -> Self {
        Self {
            status: 500,
            code,
            current_revision: None,
        }
    }
}

pub struct LocalRouteExtension {
    nonce: SessionNonce,
    surface: Box<dyn LocalSurfaceState>,
    request_exit: Box<dyn Fn() + Send + Sync>,
    product_routes: Arc<dyn RouteExtension>,
    /// Optional so an isolated fixture can build the extension without a
    /// runtime; the production composition always supplies it, and without
    /// it the instance route reports that rather than inventing an instance.
    instance: Option<Arc<dyn LocalInstanceSource>>,
    /// Where every request under `/api/` is recorded for the headless idle
    /// rule, from its arrival until it is answered. A browser runtime records
    /// too and nothing reads it.
    api_activity: Arc<LocalApiActivity>,
}

impl LocalRouteExtension {
    pub fn new(
        nonce: SessionNonce,
        surface: Box<dyn LocalSurfaceState>,
        request_exit: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::with_product_routes(nonce, surface, request_exit, Arc::new(NoLocalProductRoutes))
    }

    pub fn with_product_routes(
        nonce: SessionNonce,
        surface: Box<dyn LocalSurfaceState>,
        request_exit: impl Fn() + Send + Sync + 'static,
        product_routes: Arc<dyn RouteExtension>,
    ) -> Self {
        Self {
            nonce,
            surface,
            request_exit: Box::new(request_exit),
            product_routes,
            instance: None,
            api_activity: Arc::default(),
        }
    }

    /// Serves the instance route from `instance`, and records API requests
    /// where the runtime's idle rule reads them.
    #[must_use]
    pub(crate) fn with_instance(
        mut self,
        instance: Arc<dyn LocalInstanceSource>,
        api_activity: Arc<LocalApiActivity>,
    ) -> Self {
        self.instance = Some(instance);
        self.api_activity = api_activity;
        self
    }

    pub fn checkpoint_wal(&self) -> Result<(), LocalSurfaceFailure> {
        self.surface.checkpoint_wal()
    }

    fn instance_response(&self) -> ExtensionResponse {
        let Some(instance) = self.instance.as_ref() else {
            return failure_response(LocalSurfaceFailure::internal(
                LocalApiErrorCode::InternalError,
            ));
        };
        match serde_json::to_vec(&HttpSuccessEnvelope::new(instance.describe(&self.nonce))) {
            Ok(body) => ExtensionResponse::json_bytes(200, body),
            Err(_) => failure_response(LocalSurfaceFailure::internal(
                LocalApiErrorCode::InternalError,
            )),
        }
    }

    fn surface_response(
        &self,
        operation: impl FnOnce(&dyn LocalSurfaceState) -> Result<Vec<u8>, LocalSurfaceFailure>,
    ) -> ExtensionResponse {
        match operation(self.surface.as_ref()) {
            Ok(body) => ExtensionResponse::json_bytes(200, body),
            Err(error) => failure_response(error),
        }
    }
}

impl RouteExtension for LocalRouteExtension {
    fn handle(&self, request: ExtensionRequest) -> ExtensionResponse {
        // From arrival, before routing, until the response is built. The
        // instance route itself counts, so a client asking about a headless
        // runtime keeps it alive and the due time it is told already
        // includes the question; and a request still waiting for the
        // prepared snapshot or the storage lock keeps the runtime alive for
        // as long as it waits.
        let _in_progress = request
            .path()
            .starts_with("/api/")
            .then(|| self.api_activity.begin_request());
        match (request.method(), request.path()) {
            (RequestMethod::Get, "/") => web_asset("local.html"),
            (RequestMethod::Get, path) if is_local_spa_shell_path(path) => web_asset("local.html"),
            (RequestMethod::Get, "/runtime.txt") => {
                ExtensionResponse::text(200, RUNTIME_TEXT.to_vec())
            }
            (RequestMethod::Get, path) if is_static_web_asset_path(path) => static_web_asset(path),
            (RequestMethod::Get, "/api/v1/local/bootstrap") => {
                self.surface_response(|surface| surface.bootstrap(&self.nonce))
            }
            (RequestMethod::Get, LOCAL_INSTANCE_PATH) => self.instance_response(),
            (RequestMethod::Get, crate::LOCAL_DESIRED_WATCH_PATH) => {
                self.surface_response(|surface| surface.desired_watch())
            }
            (RequestMethod::Put, crate::LOCAL_DESIRED_WATCH_PATH) => {
                let result = if request.query() == Some("commitRevision=original") {
                    self.surface
                        .put_desired_watch_original(request.body(), false)
                } else {
                    self.surface.put_desired_watch(request.body())
                };
                match result {
                    Ok(outcome) => ExtensionResponse::json_bytes(outcome.status, outcome.body),
                    Err(error) => failure_response(error),
                }
            }
            (RequestMethod::Put, crate::LOCAL_DESIRED_WATCH_BATCH_PATH) => {
                let result = if request.query() == Some("commitRevision=original") {
                    self.surface
                        .put_desired_watch_original(request.body(), true)
                } else {
                    self.surface.put_desired_watch_batch(request.body())
                };
                match result {
                    Ok(outcome) => ExtensionResponse::json_bytes(outcome.status, outcome.body),
                    Err(error) => failure_response(error),
                }
            }
            (RequestMethod::Get, "/api/v1/local/settings") => {
                self.surface_response(|surface| surface.settings())
            }
            (RequestMethod::Put, "/api/v1/local/settings") => {
                self.surface_response(|surface| surface.put_settings(request.body()))
            }
            (RequestMethod::Get, "/api/v1/local/selection") => {
                self.surface_response(|surface| surface.selection())
            }
            (RequestMethod::Put, "/api/v1/local/selection") => {
                self.surface_response(|surface| surface.put_selection(request.body()))
            }
            (RequestMethod::Get, "/api/v1/local/history") => {
                self.surface_response(|surface| surface.history())
            }
            (RequestMethod::Get, "/api/v1/local/current-filters") => {
                self.surface_response(|surface| surface.current_filters())
            }
            (RequestMethod::Put, "/api/v1/local/current-filters") => {
                self.surface_response(|surface| surface.put_current_filters(request.body()))
            }
            (RequestMethod::Get, "/api/v1/local/saved-views") => {
                self.surface_response(|surface| surface.saved_views())
            }
            (RequestMethod::Post, "/api/v1/local/saved-views") => {
                self.surface_response(|surface| surface.create_saved_view(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/saved-views/apply") => {
                self.surface_response(|surface| surface.apply_saved_view(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/saved-views/rename") => {
                self.surface_response(|surface| surface.rename_saved_view(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/saved-views/update") => {
                self.surface_response(|surface| surface.update_saved_view(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/saved-views/duplicate") => {
                self.surface_response(|surface| surface.duplicate_saved_view(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/saved-views/delete") => {
                self.surface_response(|surface| surface.delete_saved_view(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/saved-views/delete-all") => {
                self.surface_response(|surface| surface.delete_all_saved_views(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/filters/reset") => {
                self.surface_response(|surface| surface.reset_current_filters(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/user-data-reset/prepare") => self
                .surface_response(|surface| surface.prepare_local_user_data_reset(request.body())),
            (RequestMethod::Post, "/api/v1/local/user-data-reset/confirm") => self
                .surface_response(|surface| surface.confirm_local_user_data_reset(request.body())),
            (RequestMethod::Post, "/api/v1/local/terms/pull") => {
                self.surface_response(|surface| surface.pull_term(request.body()))
            }
            (RequestMethod::Post, "/api/v1/local/exit") => {
                (self.request_exit)();
                ExtensionResponse::no_content()
            }
            (_, "/")
            | (_, "/runtime.txt")
            | (_, "/api/v1/local/bootstrap")
            | (_, LOCAL_INSTANCE_PATH)
            | (_, "/api/v1/local/settings")
            | (_, crate::LOCAL_DESIRED_WATCH_PATH)
            | (_, crate::LOCAL_DESIRED_WATCH_BATCH_PATH)
            | (_, "/api/v1/local/selection")
            | (_, "/api/v1/local/history")
            | (_, "/api/v1/local/current-filters")
            | (_, "/api/v1/local/saved-views")
            | (_, "/api/v1/local/saved-views/apply")
            | (_, "/api/v1/local/saved-views/rename")
            | (_, "/api/v1/local/saved-views/update")
            | (_, "/api/v1/local/saved-views/duplicate")
            | (_, "/api/v1/local/saved-views/delete")
            | (_, "/api/v1/local/saved-views/delete-all")
            | (_, "/api/v1/local/filters/reset")
            | (_, "/api/v1/local/user-data-reset/prepare")
            | (_, "/api/v1/local/user-data-reset/confirm")
            | (_, "/api/v1/local/terms/pull")
            | (_, "/api/v1/local/exit") => method_not_allowed(),
            _ => self.product_routes.handle(request),
        }
    }
}

fn is_local_spa_shell_path(path: &str) -> bool {
    if matches!(
        path,
        "/history" | "/saved-views" | "/sections" | "/settings" | "/watch"
    ) {
        return true;
    }

    let Some(identity) = path.strip_prefix("/sections/") else {
        return false;
    };
    let mut segments = identity.split('/');
    let Some(term) = segments.next() else {
        return false;
    };
    let Some(campus) = segments.next() else {
        return false;
    };
    let Some(index) = segments.next() else {
        return false;
    };

    segments.next().is_none()
        && [term, campus, index]
            .into_iter()
            .all(is_safe_spa_route_segment)
}

fn is_safe_spa_route_segment(segment: &str) -> bool {
    const MAX_ROUTE_SEGMENT_BYTES: usize = 64;

    !segment.is_empty()
        && segment.len() <= MAX_ROUTE_SEGMENT_BYTES
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Clone, Copy, Debug, Default)]
struct NoLocalProductRoutes;

impl RouteExtension for NoLocalProductRoutes {
    fn handle(&self, _request: ExtensionRequest) -> ExtensionResponse {
        ExtensionResponse::not_found()
    }
}

fn is_static_web_asset_path(path: &str) -> bool {
    matches!(
        path,
        "/local.html"
            | "/asset-manifest.json"
            | "/capability-manifest.json"
            | "/module-manifest.json"
            | "/runtime.txt"
    ) || path.starts_with("/assets/")
}

fn static_web_asset(path: &str) -> ExtensionResponse {
    let Some(name) = safe_asset_name(path) else {
        return ExtensionResponse::not_found();
    };
    web_asset(name)
}

fn safe_asset_name(path: &str) -> Option<&str> {
    let name = path.strip_prefix('/')?;
    if name.is_empty() || name.contains('\\') || name.contains('\0') {
        return None;
    }
    name.split('/')
        .all(|segment| !segment.is_empty() && !matches!(segment, "." | ".."))
        .then_some(name)
}

fn web_asset(name: &str) -> ExtensionResponse {
    let Some(file) = WEB_ASSETS.get_file(name) else {
        return ExtensionResponse::not_found();
    };
    ExtensionResponse::bytes(200, asset_content_type(name), file.contents().to_vec())
}

fn asset_content_type(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn method_not_allowed() -> ExtensionResponse {
    error_response(405, LocalApiErrorCode::MethodNotAllowed, None)
}

fn failure_response(error: LocalSurfaceFailure) -> ExtensionResponse {
    error_response(error.status, error.code, error.current_revision)
}

fn error_response(
    status: u16,
    code: LocalApiErrorCode,
    current_revision: Option<u64>,
) -> ExtensionResponse {
    let mut source = SystemTraceIdSource;
    let details = current_revision
        .map(|revision| vec![ApiErrorDetail::CurrentRevision { revision }])
        .unwrap_or_default();
    let body = TypedApiErrorBody::new(code, source.next_trace_id()).with_details(details);
    let envelope = TypedApiErrorEnvelope::new(body);
    let body = serde_json::to_vec(&envelope).unwrap_or_else(|_| {
        br#"{"protocolVersion":1,"error":{"code":"INTERNAL_ERROR","messageKey":"error.internal","traceId":"00000000-0000-4000-8000-000000000001","details":[]}}"#.to_vec()
    });
    ExtensionResponse::json_bytes(status, body)
}
