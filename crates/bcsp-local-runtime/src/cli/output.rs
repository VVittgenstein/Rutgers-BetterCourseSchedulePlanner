//! What the command line writes: the result envelope, the error object, the
//! exit codes, and the table that gives every error code its exit code,
//! whether repeating can succeed, and a fixed hint.
//!
//! A command writes exactly one JSON document and a line feed. Two commands
//! succeed with other output -- `help` with text, `serve` with the console
//! text of the instance it runs -- and both still answer a usage error with
//! a document. The document is assembled in memory and written once, so a
//! caller never sees half of one. Characters outside ASCII are written as
//! `\uXXXX` escapes unless `--utf8` is given: a console decoding the output
//! with its own code page cannot then change a name in it.

use bcsp_contracts::{ApiErrorCode, ApiErrorDetail, TermCampusKey, TraceId};
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use time::OffsetDateTime;

use crate::LocalApiErrorCode;

/// The version of the output structure. Fields and enumeration values are
/// only ever added within one version; anything else raises it.
pub(crate) const CLI_CONTRACT: u32 = 1;

/// The release this executable was built as.
pub(crate) const RELEASE: &str = env!("CARGO_PKG_VERSION");

/// The exit code of a command. Each one stands for a kind of next step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExitStatus {
    Success,
    Internal,
    Usage,
    InstanceUnavailable,
    Rejected,
    NotFound,
    Unavailable,
    WaitTimeout,
    WaitInterrupted,
}

impl ExitStatus {
    pub(crate) const ALL: &'static [Self] = &[
        Self::Success,
        Self::Internal,
        Self::Usage,
        Self::InstanceUnavailable,
        Self::Rejected,
        Self::NotFound,
        Self::Unavailable,
        Self::WaitTimeout,
        Self::WaitInterrupted,
    ];

    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Success => 0,
            Self::Internal => 1,
            Self::Usage => 2,
            Self::InstanceUnavailable => 3,
            Self::Rejected => 4,
            Self::NotFound => 5,
            Self::Unavailable => 6,
            Self::WaitTimeout => 7,
            Self::WaitInterrupted => 8,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Success => "SUCCESS",
            Self::Internal => "INTERNAL",
            Self::Usage => "USAGE",
            Self::InstanceUnavailable => "INSTANCE_UNAVAILABLE",
            Self::Rejected => "REJECTED",
            Self::NotFound => "NOT_FOUND",
            Self::Unavailable => "TEMPORARILY_UNAVAILABLE",
            Self::WaitTimeout => "WAIT_TIMEOUT",
            Self::WaitInterrupted => "WAIT_INTERRUPTED",
        }
    }

    pub(crate) const fn next_action(self) -> &'static str {
        match self {
            Self::Success => "Use data.",
            Self::Internal => {
                "Report the error: the command line or the instance failed, or an answer could \
                 not be decoded."
            }
            Self::Usage => {
                "Correct the command line; nothing was sent to the instance. RBCSP.exe help \
                 <command> lists the options."
            }
            Self::InstanceUnavailable => {
                "Check the instance with RBCSP.exe instance status or start it with RBCSP.exe \
                 instance start, then repeat the command."
            }
            Self::Rejected => "Change the request: it was refused as given.",
            Self::NotFound => "Change the key: the object it names does not exist.",
            Self::Unavailable => "Wait retryAfterSeconds when supplied. Otherwise retry later.",
            Self::WaitTimeout => "Inspect the last observations and repeat the wait if needed.",
            Self::WaitInterrupted => "Inspect the interruption reason before reconnecting.",
        }
    }

    /// The HTTP statuses of an instance's answer that end a command with this
    /// exit code. Any status not listed here ends it with 1.
    pub(crate) const fn http_statuses(self) -> &'static [u16] {
        match self {
            Self::InstanceUnavailable => &[403, 421],
            Self::Rejected => &[400, 405, 409, 413, 422],
            Self::NotFound => &[404],
            Self::Unavailable => &[429, 503],
            Self::Internal => &[500, 507],
            Self::Success | Self::Usage | Self::WaitTimeout | Self::WaitInterrupted => &[],
        }
    }

    /// The exit code for an error answer with `status`. 403 and 421 are
    /// reached only after the instance was found again and the request sent
    /// once more, so they mean the instance changed under the command.
    pub(crate) fn for_http_status(status: u16) -> Self {
        Self::ALL
            .iter()
            .copied()
            .find(|exit| exit.http_statuses().contains(&status))
            .unwrap_or(Self::Internal)
    }
}

/// Error codes the command line raises itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CliErrorCode {
    UsageError,
    UnknownCommand,
    InstanceNotRunning,
    PackageUnverified,
    ReceiptsUnsupported,
    InstanceStartFailed,
    InstanceStartTimeout,
    InstanceUnreachable,
    InstanceExited,
    InstanceInUse,
    InstanceStopTimeout,
    DiscoveryNotReady,
    TermNotOffered,
    TermNotPulled,
    SectionsNotFound,
    TermOutOfRange,
    NotWatchable,
    NotInWatchList,
    WatchNotActive,
    EpisodeActionRejected,
    WatchTargetNotFound,
    StaleGeneration,
    StaleRevision,
    AuthorityFull,
    LimitExceeded,
    MutationIdConflict,
    WaitTimeout,
    WaitInterrupted,
    OutputTooLarge,
    ResponseMalformed,
    Internal,
}

impl CliErrorCode {
    pub(crate) const ALL: &'static [Self] = &[
        Self::UsageError,
        Self::UnknownCommand,
        Self::InstanceNotRunning,
        Self::PackageUnverified,
        Self::ReceiptsUnsupported,
        Self::InstanceStartFailed,
        Self::InstanceStartTimeout,
        Self::InstanceUnreachable,
        Self::InstanceExited,
        Self::InstanceInUse,
        Self::InstanceStopTimeout,
        Self::DiscoveryNotReady,
        Self::TermNotOffered,
        Self::TermNotPulled,
        Self::SectionsNotFound,
        Self::TermOutOfRange,
        Self::NotWatchable,
        Self::NotInWatchList,
        Self::WatchNotActive,
        Self::EpisodeActionRejected,
        Self::WatchTargetNotFound,
        Self::StaleGeneration,
        Self::StaleRevision,
        Self::AuthorityFull,
        Self::LimitExceeded,
        Self::MutationIdConflict,
        Self::WaitTimeout,
        Self::WaitInterrupted,
        Self::OutputTooLarge,
        Self::ResponseMalformed,
        Self::Internal,
    ];

    pub(crate) const fn wire_name(self) -> &'static str {
        match self {
            Self::UsageError => "USAGE_ERROR",
            Self::UnknownCommand => "UNKNOWN_COMMAND",
            Self::InstanceNotRunning => "INSTANCE_NOT_RUNNING",
            Self::PackageUnverified => "INSTANCE_PACKAGE_UNVERIFIED",
            Self::ReceiptsUnsupported => "RECEIPTS_UNSUPPORTED",
            Self::InstanceStartFailed => "INSTANCE_START_FAILED",
            Self::InstanceStartTimeout => "INSTANCE_START_TIMEOUT",
            Self::InstanceUnreachable => "INSTANCE_UNREACHABLE",
            Self::InstanceExited => "INSTANCE_EXITED",
            Self::InstanceInUse => "INSTANCE_IN_USE",
            Self::InstanceStopTimeout => "INSTANCE_STOP_TIMEOUT",
            Self::DiscoveryNotReady => "DISCOVERY_NOT_READY",
            Self::TermNotOffered => "TERM_NOT_OFFERED",
            Self::TermNotPulled => "TERM_NOT_PULLED",
            Self::SectionsNotFound => "SECTIONS_NOT_FOUND",
            Self::TermOutOfRange => "TERM_OUT_OF_RANGE",
            Self::NotWatchable => "NOT_WATCHABLE",
            Self::NotInWatchList => "NOT_IN_WATCH_LIST",
            Self::WatchNotActive => "WATCH_NOT_ACTIVE",
            Self::EpisodeActionRejected => "EPISODE_ACTION_REJECTED",
            Self::WatchTargetNotFound => "WATCH_TARGET_NOT_FOUND",
            Self::StaleGeneration => "STALE_GENERATION",
            Self::StaleRevision => "STALE_REVISION",
            Self::AuthorityFull => "AUTHORITY_FULL",
            Self::LimitExceeded => "LIMIT_EXCEEDED",
            Self::MutationIdConflict => "MUTATION_ID_CONFLICT",
            Self::WaitTimeout => "WAIT_TIMEOUT",
            Self::WaitInterrupted => "WAIT_INTERRUPTED",

            Self::OutputTooLarge => "OUTPUT_TOO_LARGE",
            Self::ResponseMalformed => "RESPONSE_MALFORMED",
            Self::Internal => "INTERNAL",
        }
    }

    const fn entry(self) -> (ExitStatus, bool, &'static str) {
        match self {
            Self::UsageError => (
                ExitStatus::Usage,
                false,
                "Correct the argument named in details and repeat the command; RBCSP.exe help \
                 <command> lists every option.",
            ),
            Self::UnknownCommand => (
                ExitStatus::Usage,
                false,
                "Use one of the candidates in details, or run RBCSP.exe help for the list of \
                 commands.",
            ),
            Self::PackageUnverified => (
                ExitStatus::InstanceUnavailable,
                false,
                "Close the older instance from its own console and start the executable in this package.",
            ),
            Self::ReceiptsUnsupported => (
                ExitStatus::Rejected,
                false,
                "Run RBCSP.exe instance stop and start the updated instance before issuing episode commands.",
            ),
            Self::InstanceNotRunning => (
                ExitStatus::InstanceUnavailable,
                false,
                "No instance is running and --no-start was given; run RBCSP.exe instance start, \
                 or repeat the command without --no-start.",
            ),
            Self::InstanceStartFailed => (
                ExitStatus::InstanceUnavailable,
                false,
                "The headless instance could not be launched through powershell.exe; start \
                 RBCSP.exe yourself, or run RBCSP.exe serve --headless as a background job, then \
                 repeat the command.",
            ),
            Self::InstanceStartTimeout => (
                ExitStatus::InstanceUnavailable,
                true,
                "The instance did not answer before the start timeout and may still be \
                 starting; run RBCSP.exe instance status after retryAfterSeconds, or repeat the \
                 command with a longer --start-timeout.",
            ),
            Self::InstanceUnreachable => (
                ExitStatus::InstanceUnavailable,
                true,
                "The instance stopped answering; run RBCSP.exe instance status, then repeat the \
                 command.",
            ),
            Self::InstanceExited => (
                ExitStatus::InstanceUnavailable,
                true,
                "The instance exited while the command ran; repeat the command, which starts a \
                 new instance unless --no-start is given.",
            ),
            Self::InstanceInUse => (
                ExitStatus::Rejected,
                false,
                "A page is open on this instance; close the page, or repeat RBCSP.exe instance \
                 stop with --force to disconnect it as well.",
            ),
            Self::InstanceStopTimeout => (
                ExitStatus::InstanceUnavailable,
                true,
                "The instance had not finished exiting, or had not finished starting, when \
                 --wait passed; run RBCSP.exe instance status, and repeat RBCSP.exe instance \
                 stop with a longer --wait unless it reports lockRecord ABSENT.",
            ),
            Self::DiscoveryNotReady => (
                ExitStatus::Unavailable,
                true,
                "The instance has not yet listed the terms and campuses Rutgers offers, as only \
                 happens in a data folder that has never had such a listing, and serves no term \
                 until it has; RBCSP.exe service status shows discovery.availability. Wait \
                 retryAfterSeconds, or repeat the command with a longer --wait-ready; while \
                 discovery.errorCode is set, its attempts to list them are failing.",
            ),
            Self::TermNotOffered => (
                ExitStatus::Rejected,
                false,
                "Use RBCSP.exe service status to choose a visible term and an offered campus. Ready targets can be queried while publication is UNKNOWN.",
            ),
            Self::TermNotPulled => (
                ExitStatus::Rejected,
                false,
                "Run RBCSP.exe terms pull <TERM> and repeat the query when service status reports the target usable.",
            ),
            Self::TermOutOfRange | Self::NotWatchable => (
                ExitStatus::Rejected,
                false,
                "Choose a watchable term from RBCSP.exe service status.",
            ),
            Self::NotInWatchList => (
                ExitStatus::Rejected,
                false,
                "Add the section with RBCSP.exe watch add or omit --no-add.",
            ),
            Self::WatchNotActive => (
                ExitStatus::Rejected,
                false,
                "Read RBCSP.exe watch list for the current materialization stamp.",
            ),
            Self::EpisodeActionRejected => (
                ExitStatus::Rejected,
                false,
                "Check the watch mode and current episode state with RBCSP.exe watch events.",
            ),
            Self::WatchTargetNotFound => (
                ExitStatus::NotFound,
                false,
                "Read current watch, alert and episode identifiers with RBCSP.exe watch events.",
            ),
            Self::StaleGeneration => (
                ExitStatus::Unavailable,
                true,
                "Read the current watch list and retry the requested change.",
            ),
            Self::StaleRevision => (
                ExitStatus::Unavailable,
                true,
                "Read the current watch revision and retry the requested change.",
            ),
            Self::AuthorityFull => (
                ExitStatus::Unavailable,
                true,
                "Retry the request after the instance completes authority maintenance.",
            ),
            Self::LimitExceeded => (
                ExitStatus::Rejected,
                false,
                "Remove unused watches before adding additional sections.",
            ),
            Self::MutationIdConflict => (
                ExitStatus::Rejected,
                false,
                "Read the current watch list before submitting another mutation.",
            ),
            Self::WaitTimeout => (
                ExitStatus::WaitTimeout,
                false,
                "Inspect the last observations before deciding how long to wait again.",
            ),
            Self::WaitInterrupted => (
                ExitStatus::WaitInterrupted,
                true,
                "Inspect the interruption reason and watch list before reconnecting.",
            ),
            Self::SectionsNotFound => (
                ExitStatus::NotFound,
                false,
                "Find the missing sections with RBCSP.exe sections search and repeat the command with their current keys.",
            ),
            Self::OutputTooLarge => (
                ExitStatus::Rejected,
                false,
                "The result is larger than --max-bytes; repeat the command with a larger \
                 --max-bytes, or ask for less: a smaller --page-size or --limit, or the summary \
                 view.",
            ),
            Self::ResponseMalformed => (
                ExitStatus::Internal,
                false,
                "The instance answered in a form this RBCSP.exe cannot decode, which happens \
                 when RBCSP.exe was replaced while an older instance kept running; run RBCSP.exe \
                 instance stop, or end the RBCSP process if that fails too, then repeat the \
                 command.",
            ),
            Self::Internal => (
                ExitStatus::Internal,
                false,
                "The command line failed unexpectedly; report message together with the output \
                 of RBCSP.exe version.",
            ),
        }
    }
}

/// The usual HTTP status, whether repeating can succeed, and the hint of a
/// code from the shared set.
const fn shared_entry(code: ApiErrorCode) -> (u16, bool, &'static str) {
    match code {
        ApiErrorCode::MalformedRequest => (
            400,
            false,
            "HTTP 400 is exit 4 and requires correcting the request. HTTP 403 or 421 persisting after rediscovery is exit 3 and can be retried.",
        ),
        ApiErrorCode::UnsupportedProtocolVersion => (
            400,
            false,
            "The running instance speaks another protocol version; run RBCSP.exe instance stop, \
             then repeat the command so an instance of this RBCSP.exe starts.",
        ),
        ApiErrorCode::InvalidSectionKey => (
            400,
            false,
            "Correct the section key, written TERM/CAMPUS/INDEX such as 92026/NB/09223, and \
             repeat the command.",
        ),
        ApiErrorCode::InvalidCourseGroupKey => (
            404,
            false,
            "No course has that key in that term and campus; find the course with RBCSP.exe \
             courses search and repeat the command with the course key from its results.",
        ),
        ApiErrorCode::InvalidCourseVariantKey => (
            400,
            false,
            "Correct the course variant key and repeat the command.",
        ),
        ApiErrorCode::InvalidFilter => (
            400,
            false,
            "Check the visible term and its offered campuses in RBCSP.exe service status, and check filter values with RBCSP.exe filters validate.",
        ),
        ApiErrorCode::InvalidFilterOption => (
            400,
            false,
            "A filter value is not offered in that term and campus; look it up with RBCSP.exe \
             filters options, or RBCSP.exe catalog subjects or catalog core-codes, and repeat \
             the command with a value they list.",
        ),
        ApiErrorCode::SectionNotFound => (
            404,
            false,
            "No section has that index in that term and campus; find it with RBCSP.exe sections \
             search and repeat the command with a key from its results.",
        ),
        ApiErrorCode::SelectionLimitExceeded => (
            400,
            false,
            "Too many sections were given at once; split them over several commands.",
        ),
        ApiErrorCode::CatalogNotReady => (
            503,
            true,
            "Course data for the term is not downloaded yet; RBCSP.exe service status shows its \
             progress. Wait retryAfterSeconds and repeat the command.",
        ),
        ApiErrorCode::SearchDataNotReady => (
            503,
            true,
            "Search data for the targets in details is still being prepared; RBCSP.exe service \
             status shows its progress. Wait retryAfterSeconds, repeat the command with a longer \
             --wait-ready, or name with --campus only campuses whose targets service status \
             reports usable.",
        ),
        ApiErrorCode::UpstreamUnavailable => (
            503,
            true,
            "The instance could not serve the data right now, for example while it rebuilds its \
             search snapshot; wait retryAfterSeconds and repeat the command.",
        ),
        ApiErrorCode::AudioBlocked => (
            400,
            false,
            "This code concerns sound in a browser page and is not expected from a command-line \
             call; report it with the traceId.",
        ),
        ApiErrorCode::InternalError => (
            500,
            false,
            "The instance failed while answering; repeat the command once, and report the \
             traceId if it fails again.",
        ),
        ApiErrorCode::RateLimited => (
            429,
            true,
            "Too many requests were made; wait retryAfterSeconds and repeat the command.",
        ),
    }
}

/// The usual HTTP status, whether repeating can succeed, and the hint of a
/// code from the local set.
const fn local_entry(code: LocalApiErrorCode) -> (u16, bool, &'static str) {
    const REVISION: &str = "The stored value changed in between; read it again and repeat the \
                            change from the page.";
    const RESET: &str = "A data reset is confirmed in two steps from the page; start it again \
                         there.";
    match code {
        LocalApiErrorCode::MalformedRequest => (
            400,
            false,
            "HTTP 400 is exit 4 and requires correcting the request. HTTP 403 or 421 persisting after rediscovery is exit 3 and can be retried.",
        ),
        LocalApiErrorCode::UnsupportedProtocolVersion => (
            400,
            false,
            "The running instance speaks another protocol version; run RBCSP.exe instance stop, \
             then repeat the command so an instance of this RBCSP.exe starts.",
        ),
        LocalApiErrorCode::MethodNotAllowed => (
            405,
            false,
            "The instance does not accept this request on that path, which points to a release \
             mismatch; run RBCSP.exe instance stop and repeat the command.",
        ),
        LocalApiErrorCode::SettingsRevisionConflict
        | LocalApiErrorCode::UserStateRevisionConflict
        | LocalApiErrorCode::CurrentFiltersRevisionConflict
        | LocalApiErrorCode::SavedViewRevisionConflict => (409, false, REVISION),
        LocalApiErrorCode::SavedViewNotFound => (
            404,
            false,
            "The saved view no longer exists; choose one from the current list.",
        ),
        LocalApiErrorCode::SavedViewNameConflict => (
            409,
            false,
            "A saved view already has that name; choose another name.",
        ),
        LocalApiErrorCode::InvalidSavedView => (
            400,
            false,
            "The saved view is not valid; correct its name or filters.",
        ),
        LocalApiErrorCode::SavedViewIncompatible => (
            422,
            false,
            "The saved view cannot be applied to the terms offered now; choose another view.",
        ),
        LocalApiErrorCode::StorageFull => (
            507,
            false,
            "The disk holding the data folder next to RBCSP.exe is full; free space, then repeat \
             the command.",
        ),
        LocalApiErrorCode::ResetConfirmationRequired
        | LocalApiErrorCode::ResetConfirmationInvalid
        | LocalApiErrorCode::ResetConfirmationExpired => (409, false, RESET),
        LocalApiErrorCode::ResetIncomplete => (
            503,
            true,
            "A data reset is still finishing; wait retryAfterSeconds and repeat the command.",
        ),
        LocalApiErrorCode::InvalidLocalState => (
            400,
            false,
            "The instance refused a value of the request; correct it and repeat the command.",
        ),
        LocalApiErrorCode::TermOutOfRange => (
            422,
            false,
            "Choose a manual term in the local window. The current term and the next two terms are managed automatically and require no manual pull.",
        ),
        LocalApiErrorCode::TermNotPublished => (
            422,
            false,
            "Rutgers may not have published the term, or the saved discovery list may be stale. Check service status and refresh discovery.",
        ),
        LocalApiErrorCode::StorageBusy => (
            503,
            true,
            "The data folder is busy with another write; wait retryAfterSeconds and repeat the \
             command.",
        ),
        LocalApiErrorCode::InternalError => (
            500,
            false,
            "The instance failed while answering; repeat the command once, and report the \
             traceId if it fails again.",
        ),
    }
}

/// Any error code a command can end with: the command line's own, or one an
/// instance answered with, from the shared or the local set. The two server
/// sets both have MALFORMED_REQUEST, UNSUPPORTED_PROTOCOL_VERSION and
/// INTERNAL_ERROR; `codeSet` tells them apart.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ErrorCode {
    Cli(CliErrorCode),
    Shared(ApiErrorCode),
    Local(LocalApiErrorCode),
}

impl ErrorCode {
    /// Every code, server sets first.
    pub(crate) fn all() -> impl Iterator<Item = Self> {
        ApiErrorCode::ALL
            .iter()
            .map(|code| Self::Shared(*code))
            .chain(LocalApiErrorCode::ALL.iter().map(|code| Self::Local(*code)))
            .chain(CliErrorCode::ALL.iter().map(|code| Self::Cli(*code)))
    }

    pub(crate) const fn wire_name(self) -> &'static str {
        match self {
            Self::Cli(code) => code.wire_name(),
            Self::Shared(code) => code.wire_name(),
            Self::Local(code) => code.wire_name(),
        }
    }

    pub(crate) const fn source(self) -> &'static str {
        match self {
            Self::Cli(_) => "CLI",
            Self::Shared(_) | Self::Local(_) => "SERVER",
        }
    }

    pub(crate) const fn code_set(self) -> &'static str {
        match self {
            Self::Cli(_) => "CLI",
            Self::Shared(_) => "SHARED",
            Self::Local(_) => "LOCAL",
        }
    }

    /// The status an instance answers this code with, as far as the source
    /// shows one; `None` for the command line's own codes.
    pub(crate) const fn http_status(self) -> Option<u16> {
        match self {
            Self::Cli(_) => None,
            Self::Shared(code) => Some(shared_entry(code).0),
            Self::Local(code) => Some(local_entry(code).0),
        }
    }

    /// The exit code when the code arrives with its usual status.
    pub(crate) fn exit(self) -> ExitStatus {
        match self {
            Self::Cli(code) => code.entry().0,
            Self::Shared(_) | Self::Local(_) => {
                ExitStatus::for_http_status(self.http_status().unwrap_or(500))
            }
        }
    }

    pub(crate) const fn retryable(self) -> bool {
        match self {
            Self::Cli(code) => code.entry().1,
            Self::Shared(code) => shared_entry(code).1,
            Self::Local(code) => local_entry(code).1,
        }
    }

    pub(crate) const fn hint(self) -> &'static str {
        match self {
            Self::Cli(code) => code.entry().2,
            Self::Shared(code) => shared_entry(code).2,
            Self::Local(code) => local_entry(code).2,
        }
    }
}

/// A command that did not succeed.
///
/// Boxed: an error travels through many `Result`s on the way out, and the
/// success values beside it are small.
#[derive(Debug)]
pub(crate) struct CliError(Box<ErrorParts>);

#[derive(Debug)]
struct ErrorParts {
    code: ErrorCode,
    http_status: Option<u16>,
    retry_after_seconds: Option<u32>,
    message: String,
    trace_id: Option<TraceId>,
    details: Vec<serde_json::Value>,
    data: Option<serde_json::Value>,
}

impl CliError {
    pub(crate) fn cli(code: CliErrorCode, message: impl Into<String>) -> Self {
        Self(Box::new(ErrorParts {
            code: ErrorCode::Cli(code),
            http_status: None,
            retry_after_seconds: None,
            message: message.into(),
            trace_id: None,
            details: Vec::new(),
            data: None,
        }))
    }

    /// An error answer from an instance, as it was answered.
    pub(crate) fn server(
        code: ErrorCode,
        http_status: u16,
        trace_id: TraceId,
        details: &[ApiErrorDetail],
    ) -> Self {
        let retry_after_seconds = details.iter().find_map(|detail| match detail {
            ApiErrorDetail::RetryAfterSeconds { seconds } => Some(*seconds),
            _ => None,
        });
        Self(Box::new(ErrorParts {
            code,
            http_status: Some(http_status),
            retry_after_seconds,
            message: format!(
                "the instance answered HTTP {http_status} {}",
                code.wire_name()
            ),
            trace_id: Some(trace_id),
            details: details
                .iter()
                .filter_map(|detail| serde_json::to_value(detail).ok())
                .collect(),
            data: None,
        }))
    }

    #[must_use]
    pub(crate) fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.0.details.push(detail);
        self
    }

    #[must_use]
    pub(crate) fn with_data(mut self, data: serde_json::Value) -> Self {
        self.0.data = Some(data);
        self
    }

    #[must_use]
    pub(crate) fn with_http_status(mut self, status: u16) -> Self {
        self.0.http_status = Some(status);
        self
    }

    /// Sets when repeating can succeed, unless the instance already said.
    #[must_use]
    pub(crate) fn with_retry_after(mut self, seconds: u32) -> Self {
        self.0.retry_after_seconds.get_or_insert(seconds);
        self
    }

    pub(crate) const fn code(&self) -> ErrorCode {
        self.0.code
    }

    pub(crate) const fn code_name(&self) -> &'static str {
        self.0.code.wire_name()
    }

    /// The targets an instance's answer names as not ready, in its
    /// TARGET_NOT_READY details.
    pub(crate) fn not_ready_targets(&self) -> Vec<TermCampusKey> {
        self.0
            .details
            .iter()
            .filter_map(|detail| serde_json::from_value::<ApiErrorDetail>(detail.clone()).ok())
            .filter_map(|detail| match detail {
                ApiErrorDetail::TargetNotReady { target } => Some(target),
                _ => None,
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) const fn http_status(&self) -> Option<u16> {
        self.0.http_status
    }

    #[cfg(test)]
    pub(crate) fn details(&self) -> &[serde_json::Value] {
        &self.0.details
    }

    pub(crate) fn interruption_reason(&self) -> Option<&str> {
        self.0
            .details
            .iter()
            .find_map(|d| d.get("reason")?.as_str())
    }

    pub(crate) fn result_data(&self) -> Option<&serde_json::Value> {
        self.0.data.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn data(&self) -> Option<&serde_json::Value> {
        self.0.data.as_ref()
    }

    /// The exit code. An instance's answer is judged by its status; the
    /// command line's own codes by the table.
    pub(crate) fn exit(&self) -> ExitStatus {
        match (self.0.code, self.0.http_status) {
            (ErrorCode::Shared(_) | ErrorCode::Local(_), Some(status)) => {
                ExitStatus::for_http_status(status)
            }
            (code, _) => code.exit(),
        }
    }

    /// Whether repeating the command can succeed: the table's value for the
    /// code, which `describe` lists, with one exception. An instance's 403
    /// or 421 arrives only after the instance was found again and asked once
    /// more, so the instance changed while the command ran, and repeating it
    /// reaches the one there now; the shared MALFORMED_REQUEST hint says so.
    pub(crate) fn retryable(&self) -> bool {
        match self.0.code {
            ErrorCode::Cli(_) => self.0.code.retryable(),
            ErrorCode::Shared(_) | ErrorCode::Local(_) => {
                self.0.code.retryable() || self.exit() == ExitStatus::InstanceUnavailable
            }
        }
    }
}

/// `{"kind": "ARGUMENT", "name": ...}`: the argument a usage error is about.
pub(crate) fn detail_argument(name: &str) -> serde_json::Value {
    serde_json::json!({ "kind": "ARGUMENT", "name": name })
}

/// `{"kind": "CANDIDATES", "values": [...]}`: what the caller may have meant.
pub(crate) fn detail_candidates(values: &[String]) -> serde_json::Value {
    serde_json::json!({ "kind": "CANDIDATES", "values": values })
}

/// The error object of a failure document.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorObject<'a> {
    code: &'static str,
    source: &'static str,
    code_set: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_seconds: Option<u32>,
    message: &'a str,
    hint: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<TraceId>,
    details: &'a [serde_json::Value],
}

impl<'a> ErrorObject<'a> {
    fn new(error: &'a CliError) -> Self {
        let parts = &error.0;
        Self {
            code: parts.code.wire_name(),
            source: parts.code.source(),
            code_set: parts.code.code_set(),
            http_status: parts.http_status,
            retryable: error.retryable(),
            retry_after_seconds: parts.retry_after_seconds,
            message: &parts.message,
            hint: parts.code.hint(),
            trace_id: parts.trace_id,
            details: &parts.details,
        }
    }
}

/// The instance a command used, as `meta.instance` reports it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MetaInstance {
    pub(crate) origin: String,
    pub(crate) mode: Option<crate::LocalLaunchMode>,
    pub(crate) pid: Option<u32>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(crate) started_at: Option<OffsetDateTime>,
    pub(crate) launched_by_this_call: bool,
}

/// Something the caller should know that did not stop the command.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Warning {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Meta<'a> {
    release: &'static str,
    #[serde(with = "time::serde::rfc3339")]
    evaluated_at: OffsetDateTime,
    view: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instance: Option<&'a MetaInstance>,
    warnings: &'a [Warning],
}

/// How the document is written.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Style {
    pub(crate) pretty: bool,
    pub(crate) utf8: bool,
}

/// A command's successful `data`, rendered in place inside the envelope.
///
/// The value keeps its own type until it is written, so its fields come out
/// in declaration order, and a value decoded from an instance is written
/// back exactly as that type writes it.
pub(crate) struct Payload(Box<dyn Render>);

impl Payload {
    pub(crate) fn plain(value: impl Serialize + 'static) -> Self {
        Self(Box::new(Plain(value)))
    }

    /// An object with a named array of complete items and additional metadata.
    pub(crate) fn array(value: serde_json::Value, field: &'static str) -> Self {
        Self::list(JsonList { value, field })
    }

    /// A payload holding a list that `--max-bytes` may shorten.
    pub(crate) fn list(value: impl ListData + 'static) -> Self {
        Self(Box::new(Listed(value)))
    }
}

#[derive(Clone)]
struct JsonList {
    value: serde_json::Value,
    field: &'static str,
}

impl Serialize for JsonList {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(serializer)
    }
}

impl ListData for JsonList {
    fn len(&self) -> usize {
        self.value[self.field].as_array().expect("list field").len()
    }
    fn first(&self, keep: usize) -> Self {
        let mut result = self.clone();
        result.value[self.field]
            .as_array_mut()
            .expect("list field")
            .truncate(keep);
        result.value["truncated"] = serde_json::json!(SizeTruncation::new(keep, self.len()));
        result
    }
}

/// Data holding one list that can lose items from its end.
pub(crate) trait ListData: Serialize {
    fn len(&self) -> usize;

    /// A copy holding the first `keep` items, marked with
    /// [`SizeTruncation`] for the rest.
    fn first(&self, keep: usize) -> Self
    where
        Self: Sized;
}

/// `{"returned", "omitted", "reason": "MAX_BYTES"}`: how much of a list
/// `--max-bytes` left out.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct SizeTruncation {
    pub(crate) returned: usize,
    pub(crate) omitted: usize,
    pub(crate) reason: TruncationReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum TruncationReason {
    MaxBytes,
}

impl SizeTruncation {
    pub(crate) const fn new(returned: usize, total: usize) -> Self {
        Self {
            returned,
            omitted: total.saturating_sub(returned),
            reason: TruncationReason::MaxBytes,
        }
    }
}

trait Render {
    fn render(
        &self,
        frame: &Frame<'_>,
        style: Style,
        keep: Option<usize>,
    ) -> Result<Vec<u8>, serde_json::Error>;
    fn items(&self) -> Option<usize>;
}

struct Plain<T>(T);

impl<T: Serialize> Render for Plain<T> {
    fn render(
        &self,
        frame: &Frame<'_>,
        style: Style,
        _keep: Option<usize>,
    ) -> Result<Vec<u8>, serde_json::Error> {
        write_document(frame, Body::Data(&self.0), style)
    }

    fn items(&self) -> Option<usize> {
        None
    }
}

struct Listed<T>(T);

impl<T: ListData> Render for Listed<T> {
    fn render(
        &self,
        frame: &Frame<'_>,
        style: Style,
        keep: Option<usize>,
    ) -> Result<Vec<u8>, serde_json::Error> {
        match keep {
            None => write_document(frame, Body::Data(&self.0), style),
            Some(keep) => write_document(frame, Body::Data(&self.0.first(keep)), style),
        }
    }

    fn items(&self) -> Option<usize> {
        Some(self.0.len())
    }
}

/// What a command produced, before it is written.
pub(crate) struct Response {
    pub(crate) result: Result<Payload, CliError>,
    pub(crate) instance: Option<MetaInstance>,
    pub(crate) warnings: Vec<Warning>,
    /// `summary` or `full` for a command with `--view`; `None` otherwise.
    pub(crate) view: Option<&'static str>,
    /// The moment the result describes. Freshness flags in `data` are
    /// computed against it, so a command that sets them sets this too.
    pub(crate) evaluated_at: Option<OffsetDateTime>,
}

impl Response {
    pub(crate) fn success(payload: Payload) -> Self {
        Self {
            result: Ok(payload),
            instance: None,
            warnings: Vec::new(),
            view: None,
            evaluated_at: None,
        }
    }

    pub(crate) fn failure(error: CliError) -> Self {
        Self {
            result: Err(error),
            instance: None,
            warnings: Vec::new(),
            view: None,
            evaluated_at: None,
        }
    }
}

/// Everything in the envelope except `data` and `error`.
struct Frame<'a> {
    command: Option<&'a str>,
    meta: Meta<'a>,
}

enum Body<'a, T: ?Sized> {
    Data(&'a T),
    Error(&'a CliError),
}

fn write_document<T: Serialize + ?Sized>(
    frame: &Frame<'_>,
    body: Body<'_, T>,
    style: Style,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut buffer = Vec::new();
    if style.pretty {
        let mut serializer = serde_json::Serializer::with_formatter(
            &mut buffer,
            serde_json::ser::PrettyFormatter::with_indent(b"  "),
        );
        write_envelope(&mut serializer, frame, body)?;
    } else {
        let mut serializer = serde_json::Serializer::new(&mut buffer);
        write_envelope(&mut serializer, frame, body)?;
    }
    buffer.push(b'\n');
    Ok(if style.utf8 {
        buffer
    } else {
        ascii_escape(buffer)
    })
}

fn write_envelope<S: Serializer, T: Serialize + ?Sized>(
    serializer: S,
    frame: &Frame<'_>,
    body: Body<'_, T>,
) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    map.serialize_entry("cliContract", &CLI_CONTRACT)?;
    match body {
        Body::Data(data) => {
            map.serialize_entry("ok", &true)?;
            map.serialize_entry("command", &frame.command)?;
            map.serialize_entry("data", data)?;
        }
        Body::Error(error) => {
            map.serialize_entry("ok", &false)?;
            map.serialize_entry("command", &frame.command)?;
            map.serialize_entry("error", &ErrorObject::new(error))?;
            if let Some(data) = &error.0.data {
                map.serialize_entry("data", data)?;
            }
        }
    }
    map.serialize_entry("meta", &frame.meta)?;
    map.end()
}

/// Rewrites every character outside ASCII as a `\uXXXX` escape, using a
/// surrogate pair above U+FFFF.
///
/// Applied to the finished document: JSON structure is all ASCII, so any
/// other character is inside a string, where the escape means the same
/// character.
pub(crate) fn ascii_escape(document: Vec<u8>) -> Vec<u8> {
    if document.is_ascii() {
        return document;
    }
    let text = String::from_utf8_lossy(&document);
    let mut escaped = String::with_capacity(document.len() + 16);
    for character in text.chars() {
        if character.is_ascii() {
            escaped.push(character);
        } else {
            let mut units = [0_u16; 2];
            for unit in character.encode_utf16(&mut units) {
                escaped.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    escaped.into_bytes()
}

/// The finished document and the exit code that goes with it.
pub(crate) struct Written {
    pub(crate) bytes: Vec<u8>,
    pub(crate) exit: ExitStatus,
}

/// Writes `response` as the one document of the command `command`.
///
/// With `max_bytes`, a list that does not fit loses whole items from its end
/// and is marked; anything else that does not fit becomes OUTPUT_TOO_LARGE.
pub(crate) fn finish(
    response: Response,
    command: Option<&str>,
    style: Style,
    max_bytes: Option<u64>,
) -> Written {
    let Response {
        result,
        instance,
        warnings,
        view,
        evaluated_at,
    } = response;
    let frame = Frame {
        command,
        meta: Meta {
            release: RELEASE,
            evaluated_at: evaluated_at
                .unwrap_or_else(|| OffsetDateTime::now_utc().truncate_to_millisecond()),
            view,
            instance: instance.as_ref(),
            warnings: &warnings,
        },
    };
    let failure = |error| bounded_failure(error, &frame, style, max_bytes.unwrap_or(65536));
    match result {
        Err(error) => failure(error),
        Ok(payload) => match fit(&payload, &frame, style, max_bytes) {
            Ok(bytes) => Written {
                bytes,
                exit: ExitStatus::Success,
            },
            Err(error) => failure(error),
        },
    }
}

fn unverified_count(watch: &serde_json::Value) -> u64 {
    let keys = watch["unverified"].as_array().map_or(0, Vec::len);
    watch["unverifiedCount"]
        .as_u64()
        .unwrap_or_default()
        .max(keys as u64)
}

/// Keep the original exit category and the evidence needed to reconcile saved watches.
fn fit_cleanup_evidence(
    error: &CliError,
    frame: &Frame<'_>,
    mut style: Style,
    limit: u64,
    sections: Option<usize>,
) -> Option<Written> {
    let data = error.result_data()?;
    let watch = data.get("desiredWatch")?;
    let count = unverified_count(watch);
    if watch["cleanupError"].is_null() && count == 0 {
        return None;
    }

    let minimum =
        serde_json::json!({"cleanupError": watch["cleanupError"], "unverifiedCount": count});
    let fields = ["unverified", "added", "retained", "removed"];
    let mut summary = minimum.clone();
    for name in fields {
        if let Some(rows) = watch[name].as_array() {
            summary[name] = serde_json::json!([]);
            if name != "unverified" {
                summary[format!("{name}Count")] = rows.len().into();
            }
        }
    }
    // First try reducing just the key lists, preserving the other diagnostics.
    let mut payload = serde_json::Map::new();
    for (name, value) in data.as_object()? {
        if name != "desiredWatch" && !(name == "sections" && sections.is_some()) {
            payload.insert(name.clone(), value.clone());
        }
    }
    payload.insert("desiredWatch".into(), summary);
    let mut doc = serde_json::json!({
        "cliContract":CLI_CONTRACT, "ok":false, "command":frame.command,
        "error":ErrorObject::new(error), "meta":frame.meta, "data":payload,
    });
    if let Some(total) = sections {
        doc["data"]["sections"] = serde_json::json!([]);
        doc["data"]["truncated"] = serde_json::json!(SizeTruncation::new(0, total));
    }

    let encode = |doc: &serde_json::Value, style: Style| {
        let mut bytes = if style.pretty {
            serde_json::to_vec_pretty(doc)
        } else {
            serde_json::to_vec(doc)
        }
        .expect("error evidence JSON");
        bytes.push(b'\n');
        if style.utf8 {
            bytes
        } else {
            ascii_escape(bytes)
        }
    };
    let fits = |bytes: &[u8]| bytes.len() as u64 <= limit;
    let mut best = encode(&doc, style);
    if !fits(&best) {
        let mut header = ErrorObject::new(error);
        header.message = error.code_name();
        header.details = &[];
        let meta = Meta {
            instance: None,
            warnings: &[],
            ..frame.meta
        };
        doc["error"] = serde_json::json!(header);
        doc["meta"] = serde_json::json!(meta);
        best = encode(&doc, style);
    }
    if !fits(&best) {
        style.pretty = false;
        doc["error"]["hint"] = "Use RBCSP.exe watch list to check the saved entries.".into();
        best = encode(&doc, style);
        if !fits(&best) {
            doc["data"] = serde_json::json!({"desiredWatch":minimum});
            best = encode(&doc, style);
            if !fits(&best) {
                return None;
            }
        }
    }

    // Unconfirmed keys have first claim on the remaining bytes. Each list
    // keeps a complete prefix, measured after encoding and ASCII escaping.
    for name in fields {
        let Some(rows) = watch[name].as_array() else {
            continue;
        };
        let originally_present = doc["data"]["desiredWatch"].get(name).is_some();
        let mut keep = 0;
        let (mut low, mut high) = (1, rows.len());
        while low <= high {
            let n = low + (high - low) / 2;
            doc["data"]["desiredWatch"][name] = serde_json::json!(&rows[..n]);
            let bytes = encode(&doc, style);
            if fits(&bytes) {
                keep = n;
                best = bytes;
                low = n + 1;
            } else {
                high = n - 1;
            }
        }
        if keep > 0 || originally_present {
            doc["data"]["desiredWatch"][name] = serde_json::json!(&rows[..keep]);
        } else {
            doc["data"]["desiredWatch"]
                .as_object_mut()
                .unwrap()
                .remove(name);
        }
    }
    Some(Written {
        bytes: best,
        exit: error.exit(),
    })
}

fn bounded_failure(mut error: CliError, frame: &Frame<'_>, style: Style, limit: u64) -> Written {
    let render = |frame: &Frame<'_>, error: &CliError, style| {
        write_document::<()>(frame, Body::Error(error), style)
            .unwrap_or_else(|_| fallback_document(frame.command))
    };
    let fits = |bytes: &[u8]| bytes.len() as u64 <= limit;
    let full = render(frame, &error, style);
    if fits(&full) {
        return Written {
            bytes: full,
            exit: error.exit(),
        };
    }
    let mut omitted_sections = None;
    if error.code() == ErrorCode::Cli(CliErrorCode::WaitTimeout)
        && let Some(sections) = error
            .0
            .data
            .as_mut()
            .and_then(|v| v.get_mut("sections"))
            .and_then(|v| v.as_array_mut())
    {
        let rows = std::mem::take(sections);
        let mut best = None;
        let (mut low, mut high) = (0, rows.len());
        while low <= high {
            let keep = low + (high - low) / 2;
            let data = error.0.data.as_mut().unwrap();
            data["sections"] = serde_json::json!(&rows[..keep]);
            data["truncated"] = serde_json::json!(SizeTruncation::new(keep, rows.len()));
            let bytes = render(frame, &error, style);
            if fits(&bytes) {
                best = Some(bytes);
                low = keep + 1;
            } else if keep == 0 {
                break;
            } else {
                high = keep - 1;
            }
        }
        if let Some(bytes) = best {
            return Written {
                bytes,
                exit: error.exit(),
            };
        }
        omitted_sections = Some(rows.len());
    }
    if let Some(summary) = fit_cleanup_evidence(&error, frame, style, limit, omitted_sections) {
        return summary;
    }
    if omitted_sections.is_some() {
        error = CliError::cli(
            CliErrorCode::OutputTooLarge,
            "The timeout summary exceeds --max-bytes.",
        );
    }
    error.0.details.clear();
    error.0.data = None;
    error.0.message = error.0.message.chars().take(100).collect();
    let small = Frame {
        command: frame.command,
        meta: Meta {
            warnings: &[],
            instance: None,
            ..frame.meta
        },
    };
    let bytes = render(&small, &error, style);
    if fits(&bytes) {
        return Written {
            bytes,
            exit: error.exit(),
        };
    }
    error.0.message = error.code_name().into();
    let mut bytes = render(
        &small,
        &error,
        Style {
            pretty: false,
            ..style
        },
    );
    if !fits(&bytes) {
        // Only bounded contract strings remain: a known command name, stable
        // error code, release and UTC timestamp. This fits the 1 KiB CLI minimum.
        let minimal = serde_json::json!({"cliContract":CLI_CONTRACT,"command":small.command,"ok":false,
            "error":{"code":error.code_name(),"codeSet":error.code().code_set(),"source":error.code().source(),
                "message":error.code_name(),"retryable":error.retryable(),"details":[],
                "hint":"See RBCSP.exe describe for this error."},"meta":small.meta});
        bytes = serde_json::to_vec(&minimal).expect("minimal error envelope");
        bytes.push(b'\n');
    }
    Written {
        bytes,
        exit: error.exit(),
    }
}

fn fit(
    payload: &Payload,
    frame: &Frame<'_>,
    style: Style,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>, CliError> {
    let render = |keep: Option<usize>| {
        payload.0.render(frame, style, keep).map_err(|error| {
            CliError::cli(
                CliErrorCode::Internal,
                format!("the result could not be written as JSON: {error}"),
            )
        })
    };
    let full = render(None)?;
    let Some(limit) = max_bytes else {
        return Ok(full);
    };
    let fits = |bytes: &[u8]| u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= limit;
    if fits(&full) {
        return Ok(full);
    }
    let too_large = |size: usize| {
        let error = CliError::cli(
            CliErrorCode::OutputTooLarge,
            format!("the result is {size} bytes and --max-bytes is {limit}"),
        );
        // A successful observation can still have an unconfirmed cleanup.
        // Recover it from the already-rendered document only on this error path.
        if frame.command == Some("watch wait")
            && let Ok(mut envelope) = serde_json::from_slice::<serde_json::Value>(&full)
            && let Some(watch) = envelope["data"].get_mut("desiredWatch")
        {
            let count = unverified_count(watch);
            if !watch["cleanupError"].is_null() || count > 0 {
                watch["unverifiedCount"] = count.into();
                return error.with_data(serde_json::json!({"desiredWatch": watch.take()}));
            }
        }
        error
    };
    let Some(items) = payload.0.items() else {
        return Err(too_large(full.len()));
    };
    // The largest number of leading items that still fits. Fewer items never
    // make the document longer, so whether a count fits is true up to some
    // count and false after it; the search raises `low` only past a count
    // that fitted, so the last fitting rendering kept is that of the
    // largest count that fits.
    let mut fitting: Option<Vec<u8>> = None;
    let mut smallest = None;
    let (mut low, mut high) = (0_usize, items);
    while low < high {
        let middle = low + (high - low) / 2;
        let candidate = render(Some(middle))?;
        if fits(&candidate) {
            fitting = Some(candidate);
            low = middle + 1;
        } else {
            if middle == 0 {
                smallest = Some(candidate.len());
            }
            high = middle;
        }
    }
    match fitting {
        Some(bytes) => Ok(bytes),
        None => Err(too_large(smallest.unwrap_or(full.len()))),
    }
}

/// A document written without serde, for the one case where serde itself
/// failed: the caller still gets JSON it can read.
fn fallback_document(command: Option<&str>) -> Vec<u8> {
    let command = command
        .map(|command| format!("\"{}\"", command.replace(['"', '\\'], "")))
        .unwrap_or_else(|| "null".to_owned());
    format!(
        "{{\"cliContract\":{CLI_CONTRACT},\"ok\":false,\"command\":{command},\"error\":{{\"code\":\"INTERNAL\",\"source\":\"CLI\",\"codeSet\":\"CLI\",\"retryable\":false,\"message\":\"the result could not be written as JSON\",\"hint\":\"{}\",\"details\":[]}},\"meta\":{{\"release\":\"{RELEASE}\",\"view\":null,\"warnings\":[]}}}}\n",
        CliErrorCode::Internal.entry().2
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(bytes: &[u8]) -> serde_json::Value {
        assert_eq!(
            bytes.last(),
            Some(&b'\n'),
            "a document ends with a line feed"
        );
        serde_json::from_slice(bytes).expect("a JSON document")
    }

    #[derive(Clone, Serialize)]
    struct Names {
        title: String,
        items: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        truncated: Option<SizeTruncation>,
    }

    impl ListData for Names {
        fn len(&self) -> usize {
            self.items.len()
        }

        fn first(&self, keep: usize) -> Self {
            Self {
                title: self.title.clone(),
                items: self.items[..keep].to_vec(),
                truncated: Some(SizeTruncation::new(keep, self.items.len())),
            }
        }
    }

    fn names(count: usize) -> Names {
        Names {
            title: "names".to_owned(),
            items: (0..count).map(|index| format!("item-{index:04}")).collect(),
            truncated: None,
        }
    }

    #[test]
    fn small_error_envelopes_keep_cleanup_failures_and_a_prefix_of_unverified_keys() {
        let keys: Vec<_> = (0..160).map(|i| format!("92026/NB/{i:05}")).collect();
        for code in [
            CliErrorCode::WaitInterrupted,
            CliErrorCode::InstanceUnreachable,
            CliErrorCode::WaitTimeout,
        ] {
            for pretty in [false, true] {
                let error=CliError::cli(code,"long diagnostic ".repeat(300))
                    .with_detail(serde_json::json!({"extra":"x".repeat(2048)}))
                    .with_data(serde_json::json!({
                        "reason":"CONNECTION_LOST", "sections":[{"note":"x".repeat(2048)}],
                        "desiredWatch":{"added":keys,"retained":keys,"removed":[],"unverified":keys,"cleanupError":"MUTATION_UNCONFIRMED"}
                    }));
                let expected = error.exit();
                let written = finish(
                    Response::failure(error),
                    Some("watch wait"),
                    Style {
                        pretty,
                        utf8: false,
                    },
                    Some(1024),
                );
                assert_eq!(written.exit, expected);
                assert!(written.bytes.len() <= 1024);
                let document: serde_json::Value = serde_json::from_slice(&written.bytes).unwrap();
                let watch = &document["data"]["desiredWatch"];
                assert_eq!(watch["cleanupError"], "MUTATION_UNCONFIRMED");
                assert_eq!(watch["unverifiedCount"], keys.len());
                let prefix = watch["unverified"].as_array().unwrap();
                assert!(
                    !prefix.is_empty() && prefix.len() < keys.len(),
                    "{document}"
                );
                assert_eq!(
                    watch["unverified"],
                    serde_json::json!(&keys[..prefix.len()])
                );
            }
        }
    }

    #[test]
    fn an_oversized_open_result_keeps_the_unconfirmed_cleanup() {
        let keys: Vec<_> = (0..80).map(|i| format!("92026/NB/{i:05}")).collect();
        for unconfirmed in [&keys[..1], &keys[..]] {
            let success = serde_json::json!({
                "result":"OPEN", "observation":{"source":"OPEN_OBSERVATION","padding":"x".repeat(1600)},
                "desiredWatch":{"added":unconfirmed,"removed":[],"retained":[],
                    "unverified":unconfirmed,"cleanupError":"INSTANCE_UNREACHABLE"}
            });
            let written = finish(
                Response::success(Payload::plain(success)),
                Some("watch wait"),
                Style::default(),
                Some(1024),
            );
            assert_eq!(written.exit.code(), 4);
            assert!(written.bytes.len() <= 1024);
            let doc: serde_json::Value = serde_json::from_slice(&written.bytes).unwrap();
            assert_eq!(doc["error"]["code"], "OUTPUT_TOO_LARGE");
            let watch = &doc["data"]["desiredWatch"];
            assert_eq!(watch["cleanupError"], "INSTANCE_UNREACHABLE");
            assert_eq!(watch["unverifiedCount"], unconfirmed.len());
            let prefix = watch["unverified"].as_array().unwrap();
            assert!(!prefix.is_empty());
            if unconfirmed.len() > 1 {
                assert!(prefix.len() < unconfirmed.len());
            }
            assert_eq!(
                watch["unverified"],
                serde_json::json!(&unconfirmed[..prefix.len()])
            );
        }
    }

    #[test]
    fn every_error_code_has_an_exit_code_a_retry_rule_and_a_hint() {
        let mut seen = std::collections::BTreeSet::new();
        for code in ErrorCode::all() {
            assert!(
                seen.insert((code.code_set(), code.wire_name())),
                "{code:?} is listed twice"
            );
            assert!(!code.hint().is_empty(), "{code:?}");
            assert!(code.hint().ends_with('.'), "{code:?}: a hint is a sentence");
            assert!(code.hint().is_ascii(), "{code:?}");
            let exit = code.exit();
            assert_ne!(exit, ExitStatus::Success, "{code:?}");
            if let Some(status) = code.http_status() {
                assert_eq!(exit, ExitStatus::for_http_status(status), "{code:?}");
            }
        }
        assert_eq!(
            seen.len(),
            ApiErrorCode::ALL.len() + LocalApiErrorCode::ALL.len() + CliErrorCode::ALL.len()
        );
        assert_eq!(ApiErrorCode::ALL.len(), 15);
        assert_eq!(LocalApiErrorCode::ALL.len(), 21);
    }

    #[test]
    fn an_error_of_the_command_line_is_as_retryable_as_describe_says() {
        // describe lists the table's value; the error object a command
        // writes must say the same, whatever exit code the code has.
        for code in CliErrorCode::ALL {
            let error = CliError::cli(*code, "a message");
            assert_eq!(
                error.retryable(),
                ErrorCode::Cli(*code).retryable(),
                "{code:?}"
            );
            let written = finish(Response::failure(error), None, Style::default(), None);
            assert_eq!(
                document(&written.bytes)["error"]["retryable"],
                ErrorCode::Cli(*code).retryable(),
                "{code:?}"
            );
        }
        // Exit 3 does not make a code retryable by itself.
        let not_running = CliError::cli(CliErrorCode::InstanceNotRunning, "");
        assert_eq!(not_running.exit(), ExitStatus::InstanceUnavailable);
        assert!(!not_running.retryable());
        assert!(!CliError::cli(CliErrorCode::InstanceStartFailed, "").retryable());
        // An instance's own code keeps its table value at its usual status.
        let trace: TraceId = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let refused = CliError::server(
            ErrorCode::Shared(ApiErrorCode::MalformedRequest),
            400,
            trace,
            &[],
        );
        assert_eq!(refused.exit(), ExitStatus::Rejected);
        assert!(!refused.retryable());
    }

    #[test]
    fn statuses_map_to_the_exit_codes_the_table_lists() {
        for exit in ExitStatus::ALL {
            for status in exit.http_statuses() {
                assert_eq!(ExitStatus::for_http_status(*status), *exit, "{status}");
            }
        }
        assert_eq!(ExitStatus::for_http_status(418), ExitStatus::Internal);
        let codes: Vec<u8> = ExitStatus::ALL.iter().map(|exit| exit.code()).collect();
        assert_eq!(codes, (0..=8).collect::<Vec<u8>>());
    }

    #[test]
    fn a_server_error_keeps_its_code_and_is_judged_by_its_status() {
        let trace: TraceId = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let error = CliError::server(
            ErrorCode::Shared(ApiErrorCode::MalformedRequest),
            421,
            trace,
            &[],
        );
        assert_eq!(error.exit(), ExitStatus::InstanceUnavailable);
        assert!(error.retryable());
        let busy = CliError::server(
            ErrorCode::Local(LocalApiErrorCode::StorageBusy),
            503,
            trace,
            &[ApiErrorDetail::RetryAfterSeconds { seconds: 7 }],
        )
        .with_retry_after(2);
        assert_eq!(busy.exit(), ExitStatus::Unavailable);
        let written = finish(
            Response::failure(busy),
            Some("instance stop"),
            Style::default(),
            None,
        );
        let value = document(&written.bytes);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "STORAGE_BUSY");
        assert_eq!(value["error"]["codeSet"], "LOCAL");
        assert_eq!(value["error"]["source"], "SERVER");
        assert_eq!(value["error"]["httpStatus"], 503);
        assert_eq!(value["error"]["retryable"], true);
        // The instance's own retry time wins over the command line's.
        assert_eq!(value["error"]["retryAfterSeconds"], 7);
        assert_eq!(value["error"]["details"][0]["kind"], "RETRY_AFTER_SECONDS");
        assert_eq!(value["error"]["traceId"], trace.to_string());
        assert_eq!(written.exit, ExitStatus::Unavailable);
    }

    #[test]
    fn the_envelope_has_its_fields_in_order_and_ends_with_a_line_feed() {
        let written = finish(
            Response::success(Payload::plain(serde_json::json!({ "x": 1 }))),
            Some("version"),
            Style::default(),
            None,
        );
        let text = String::from_utf8(written.bytes.clone()).unwrap();
        assert!(
            text.starts_with("{\"cliContract\":1,\"ok\":true,\"command\":\"version\",\"data\":"),
            "{text}"
        );
        assert!(text.ends_with("}\n"));
        assert_eq!(text.matches('\n').count(), 1, "compact output is one line");
        let value = document(&written.bytes);
        assert_eq!(value["meta"]["release"], RELEASE);
        assert!(value["meta"]["view"].is_null());
        assert_eq!(value["meta"]["warnings"], serde_json::json!([]));
        assert!(
            value["meta"]["evaluatedAt"]
                .as_str()
                .is_some_and(|text| text.ends_with('Z'))
        );
        assert_eq!(written.exit, ExitStatus::Success);

        let pretty = finish(
            Response::success(Payload::plain(serde_json::json!({ "x": 1 }))),
            Some("version"),
            Style {
                pretty: true,
                utf8: false,
            },
            None,
        );
        let text = String::from_utf8(pretty.bytes).unwrap();
        assert!(
            text.starts_with("{\n  \"cliContract\": 1,\n  \"ok\": true,"),
            "{text}"
        );
        assert!(!text.contains('\r'));
    }

    #[test]
    fn characters_outside_ascii_are_escaped_unless_utf8_is_asked_for() {
        let data = serde_json::json!({ "name": "Zoë 张 🎓" });
        let escaped = finish(
            Response::success(Payload::plain(data.clone())),
            Some("version"),
            Style::default(),
            None,
        );
        assert!(escaped.bytes.is_ascii());
        let text = String::from_utf8(escaped.bytes.clone()).unwrap();
        // U+00EB, U+5F20, and U+1F393 as its surrogate pair.
        let backslash = '\\';
        let expected =
            format!("Zo{backslash}u00eb {backslash}u5f20 {backslash}ud83c{backslash}udf93");
        assert!(text.contains(&expected), "{text}");
        assert_eq!(
            document(&escaped.bytes)["data"],
            data,
            "the escapes mean the same text"
        );

        let raw = finish(
            Response::success(Payload::plain(data.clone())),
            Some("version"),
            Style {
                pretty: false,
                utf8: true,
            },
            None,
        );
        assert!(
            String::from_utf8(raw.bytes.clone())
                .unwrap()
                .contains("Zoë 张 🎓")
        );
        assert_eq!(document(&raw.bytes)["data"], data);
    }

    #[test]
    fn a_list_too_large_for_max_bytes_loses_whole_items_from_its_end() {
        let full = finish(
            Response::success(Payload::list(names(200))),
            Some("test list"),
            Style::default(),
            None,
        );
        let limit = 2_048_u64;
        assert!(full.bytes.len() as u64 > limit);
        let written = finish(
            Response::success(Payload::list(names(200))),
            Some("test list"),
            Style::default(),
            Some(limit),
        );
        assert_eq!(written.exit, ExitStatus::Success);
        assert!(
            written.bytes.len() as u64 <= limit,
            "{}",
            written.bytes.len()
        );
        let value = document(&written.bytes);
        let items = value["data"]["items"].as_array().expect("items");
        let returned = items.len();
        assert!(returned > 0 && returned < 200);
        // Whole items, from the front, in order.
        for (index, item) in items.iter().enumerate() {
            assert_eq!(item, &format!("item-{index:04}"));
        }
        assert_eq!(
            value["data"]["truncated"],
            serde_json::json!({ "returned": returned, "omitted": 200 - returned, "reason": "MAX_BYTES" })
        );
        // The most that fits: one more item would not.
        let one_more = finish(
            Response::success(Payload::plain(names(200).first(returned + 1))),
            Some("test list"),
            Style::default(),
            None,
        );
        assert!(one_more.bytes.len() as u64 > limit);
    }

    #[test]
    fn a_list_that_fits_is_left_whole_and_unmarked() {
        let written = finish(
            Response::success(Payload::list(names(3))),
            Some("test list"),
            Style::default(),
            Some(65_536),
        );
        let value = document(&written.bytes);
        assert_eq!(value["data"]["items"].as_array().unwrap().len(), 3);
        assert!(value["data"].get("truncated").is_none());
    }

    #[test]
    fn a_result_that_cannot_be_shortened_fails_with_output_too_large() {
        let written = finish(
            Response::success(Payload::plain(
                serde_json::json!({ "blob": "x".repeat(5_000) }),
            )),
            Some("instance status"),
            Style::default(),
            Some(1_024),
        );
        assert_eq!(written.exit, ExitStatus::Rejected);
        let value = document(&written.bytes);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "OUTPUT_TOO_LARGE");
        assert_eq!(value["command"], "instance status");

        // A list whose envelope alone is too large fails the same way.
        let mut huge = names(2);
        huge.title = "t".repeat(5_000);
        let written = finish(
            Response::success(Payload::list(huge)),
            Some("test list"),
            Style::default(),
            Some(1_024),
        );
        assert_eq!(
            document(&written.bytes)["error"]["code"],
            "OUTPUT_TOO_LARGE"
        );
    }

    #[test]
    fn a_document_written_by_hand_is_still_json() {
        let value = document(&fallback_document(Some("instance \"status\"")));
        assert_eq!(value["error"]["code"], "INTERNAL");
        assert_eq!(value["command"], "instance status");
        assert_eq!(
            document(&fallback_document(None))["command"],
            serde_json::Value::Null
        );
    }
}
