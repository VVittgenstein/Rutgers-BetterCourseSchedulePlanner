//! What the query commands share: reaching the instance, reading a term the
//! way the caller wrote it, waiting while what a request needs is not ready,
//! and building the filters of a search.
//!
//! Every request is built with the contract's own types and checked by
//! their own validation before an instance is reached, so a request the
//! instance would refuse as malformed ends here with exit 2 instead.
//!
//! An answer that may mean only that something is not ready yet is judged
//! against the instance's service status before the command waits for it:
//! the instance's first listing of terms and campuses is waited for; data
//! being prepared is waited for; data of a term the instance prepares only
//! once it is pulled in the page, and a term its listing does not have, end
//! the command at once, since no wait changes them.

use std::time::{Duration, Instant};

use bcsp_application::PRODUCT_SERVICE_STATUS_PATH;
use bcsp_contracts::{
    ApiErrorCode, ApiErrorDetail, CatalogDiscoveryAvailability, CatalogSubjectCode, CoreFilterV1,
    CourseSortFieldV1, CourseSortV1, FilterRequestV1, FilterSearchTextV1, FilterSetModeV1,
    FilterTokenV1, FilterValueError, FilterValuesInputV1, IncludeIncompleteV3, LiveOpenStateV1,
    MAX_AVAILABILITY_WINDOWS, MAX_FILTER_VALUES_PER_FIELD, MeetingLocationFilterV2,
    NormalizedFilterValuesV1, PageRequestV1, PermissionFilterV1, PrerequisiteFilterV1,
    SectionIndex, SectionSortFieldV1, SectionSortV1, ServiceStatusV2, ServiceTargetStatusV2,
    ServiceTermPublicationV2, ServiceTermWindowV2, ServiceWorkStateV2, SortDirectionV1,
    TermCampusKey, TermId, UserModalityV3, UserSynchronicityV3,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use time::OffsetDateTime;

use crate::LocalHeadlessIdleExit;
use crate::cli::args::{ParsedArgs, usage};
use crate::cli::discover::{Reach, StartPlan};
use crate::cli::http::{InstanceClient, NOT_READY_INTERVAL, RetryPolicy};
use crate::cli::input::TermArg;
use crate::cli::output::{CliError, CliErrorCode, ErrorCode, Payload, Response, detail_argument};
use crate::cli::{Invocation, Progress};

/// The term `term` names in an instance's term `window`.
pub(super) fn resolve_term(term: &TermArg, window: &ServiceTermWindowV2) -> TermId {
    match term {
        TermArg::Id(id) => id.clone(),
        TermArg::Current => window.current_term.clone(),
        TermArg::Next => window.next_term.clone(),
    }
}

/// What one attempt at a request found.
pub(super) enum Attempt<T> {
    /// The answer.
    Ready(T),
    /// Something the request needs is not ready yet: it is made again every
    /// 2 seconds while `--wait-ready` lasts, and the command ends with this
    /// error once that has passed.
    NotYet(CliError),
}

/// Whether nothing is being done for a target: no work queued or running,
/// and no retry due. The page offers its Pull button for such a target.
fn idle(target: &ServiceTargetStatusV2) -> bool {
    match target.work_state {
        ServiceWorkStateV2::Queued | ServiceWorkStateV2::Running => false,
        ServiceWorkStateV2::RetryWait => target.next_retry_at.is_none(),
        ServiceWorkStateV2::Idle => true,
    }
}

/// The targets among `targets` that wait for someone to pull their term:
/// the term is in the window but not one the instance prepares by itself,
/// and the target is not usable while nothing is being done for it. The
/// instance asks for no download of such a target, so no wait makes it
/// ready.
fn awaiting_pull(status: &ServiceStatusV2, targets: &[TermCampusKey]) -> Vec<TermCampusKey> {
    targets
        .iter()
        .filter(|target| {
            let pulled_only = status
                .term_window
                .visible_terms
                .iter()
                .any(|term| &term.term == target.term() && !term.auto_managed);
            pulled_only
                && status
                    .targets
                    .iter()
                    .any(|entry| &entry.target == *target && !entry.usable && idle(entry))
        })
        .cloned()
        .collect()
}

/// Whether the instance's listing can have a campus for `term`, as its
/// service status tells.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TermOffer {
    /// The term is outside the instance's term window.
    OutsideWindow,
    /// Rutgers has not published the term.
    Unpublished,
    /// The term is in the window and not known to be unpublished.
    InWindow,
}

fn term_offer(status: &ServiceStatusV2, term: &TermId) -> TermOffer {
    match status
        .term_window
        .visible_terms
        .iter()
        .find(|visible| &visible.term == term)
    {
        None => TermOffer::OutsideWindow,
        Some(visible) if visible.publication == ServiceTermPublicationV2::Unpublished => {
            TermOffer::Unpublished
        }
        Some(_) => TermOffer::InWindow,
    }
}

/// `{"kind": "TERM", ...}`: what the service status says about `term`.
fn term_detail(status: &ServiceStatusV2, term: &TermId) -> serde_json::Value {
    match status
        .term_window
        .visible_terms
        .iter()
        .find(|visible| &visible.term == term)
    {
        Some(visible) => serde_json::json!({
            "kind": "TERM",
            "term": term,
            "inTermWindow": true,
            "publication": visible.publication,
            "autoManaged": visible.auto_managed,
            "manualPullAllowed": visible.manual_pull_allowed,
        }),
        None => serde_json::json!({ "kind": "TERM", "term": term, "inTermWindow": false }),
    }
}

/// The instance has not listed the terms and campuses Rutgers offers yet.
pub(super) fn discovery_not_ready(status: &ServiceStatusV2) -> CliError {
    CliError::cli(
        CliErrorCode::DiscoveryNotReady,
        "the instance has not yet listed the terms and campuses Rutgers offers, and serves none \
         of them until it has",
    )
    .with_detail(serde_json::json!({
        "kind": "DISCOVERY",
        "availability": status.discovery.availability,
        "errorCode": status.discovery.error.as_ref().map(|error| &error.code),
    }))
}

/// Targets of a term the instance prepares only once it is pulled, with
/// nothing downloading them.
fn term_not_pulled(status: &ServiceStatusV2, targets: &[TermCampusKey]) -> CliError {
    let term = targets[0].term();
    let campuses: Vec<&str> = targets
        .iter()
        .map(|target| target.campus().as_str())
        .collect();
    let mut error = CliError::cli(
        CliErrorCode::TermNotPulled,
        format!(
            "the instance has no course data of term {term} on {} and is not downloading it: \
             request it with RBCSP.exe terms pull {term}",
            campuses.join(", ")
        ),
    )
    .with_detail(term_detail(status, term));
    for target in targets {
        error = error.with_detail(
            serde_json::to_value(ApiErrorDetail::TargetNotReady {
                target: target.clone(),
            })
            .expect("a target is JSON"),
        );
    }
    error
}

/// A term the instance's listing has no campus for.
fn term_not_offered(status: &ServiceStatusV2, term: &TermId, offer: TermOffer) -> CliError {
    let message = match offer {
        TermOffer::OutsideWindow => {
            format!(
                "term {term} is outside the term window of the instance, which offers no campus for it"
            )
        }
        TermOffer::Unpublished | TermOffer::InWindow => format!(
            "Rutgers has not published term {term}, and the instance's listing of terms and \
             campuses has no campus for it"
        ),
    };
    CliError::cli(CliErrorCode::TermNotOffered, message)
        .with_detail(detail_argument("--term"))
        .with_detail(term_detail(status, term))
}

/// A running instance a query command asks, with its repeat rules.
pub(super) struct Query<'reach, 'package> {
    pub(super) client: InstanceClient<'reach, 'package>,
    pub(super) policy: RetryPolicy,
    /// When `--timeout` runs out.
    deadline: Instant,
    window: Option<ServiceTermWindowV2>,
    evaluated_at: Option<OffsetDateTime>,
}

impl Query<'_, '_> {
    /// The service status, whose term window also resolves `current` and
    /// `next` for the rest of the command.
    pub(super) fn service_status(
        &mut self,
        progress: &mut Progress<'_>,
    ) -> Result<ServiceStatusV2, CliError> {
        progress.note(format_args!("reading {PRODUCT_SERVICE_STATUS_PATH}"));
        let status: ServiceStatusV2 =
            self.client
                .get_data(PRODUCT_SERVICE_STATUS_PATH, self.policy, progress)?;
        self.window = Some(status.term_window.clone());
        Ok(status)
    }

    pub(super) fn term_window(
        &mut self,
        progress: &mut Progress<'_>,
    ) -> Result<&ServiceTermWindowV2, CliError> {
        if self.window.is_none() {
            self.service_status(progress)?;
        }
        Ok(self
            .window
            .as_ref()
            .expect("the term window was read above"))
    }

    /// The term `term` names: itself, or the current or next term of the
    /// instance's term window, read once for the whole command.
    pub(super) fn term(
        &mut self,
        term: &TermArg,
        progress: &mut Progress<'_>,
    ) -> Result<TermId, CliError> {
        if let TermArg::Id(id) = term {
            return Ok(id.clone());
        }
        let resolved = resolve_term(term, self.term_window(progress)?);
        progress.note(format_args!("{term} is term {resolved}"));
        Ok(resolved)
    }

    /// Posts `payload`, a request about term `term`, to `path` and decodes
    /// the answer; while the answer says that what it needs is not ready
    /// yet, posts it again every 2 seconds for `--wait-ready`.
    pub(super) fn post<P: Serialize, T: DeserializeOwned>(
        &mut self,
        path: &str,
        payload: &P,
        term: &TermId,
        progress: &mut Progress<'_>,
    ) -> Result<T, CliError> {
        self.until_ready(progress, |query, progress| {
            progress.note(format_args!("asking {path}"));
            // A busy instance and one that changed under the command are
            // still the client's to handle; an answer that something is not
            // ready comes back at once, to be judged here.
            let once = RetryPolicy {
                wait_ready: Duration::ZERO,
                ..query.policy
            };
            match query.client.post_data(path, payload, once, progress) {
                Ok(data) => Ok(Attempt::Ready(data)),
                Err(error) => query.judge(error, term, progress).map(Attempt::NotYet),
            }
        })
    }

    /// Makes `attempt` until it is ready, every 2 seconds while
    /// `--wait-ready` lasts, within `--timeout`. When that has passed, the
    /// command ends with the error of the last attempt, and when to try
    /// again.
    pub(super) fn until_ready<T>(
        &mut self,
        progress: &mut Progress<'_>,
        mut attempt: impl FnMut(&mut Self, &mut Progress<'_>) -> Result<Attempt<T>, CliError>,
    ) -> Result<T, CliError> {
        let until = (Instant::now() + self.policy.wait_ready).min(self.deadline);
        loop {
            let error = match attempt(self, progress)? {
                Attempt::Ready(value) => return Ok(value),
                Attempt::NotYet(error) => error,
            };
            if Instant::now() + NOT_READY_INTERVAL > until {
                let seconds = u32::try_from(NOT_READY_INTERVAL.as_secs()).unwrap_or(u32::MAX);
                return Err(error.with_retry_after(seconds));
            }
            progress.note(format_args!(
                "{} for now; asking again in {} s",
                error.code_name(),
                NOT_READY_INTERVAL.as_secs()
            ));
            progress.sleep(NOT_READY_INTERVAL)?;
        }
    }

    /// Whether `error`, the answer to a request about term `term`, means
    /// only that something the request needs is not ready yet. `Ok` holds
    /// the error to end with once waiting has passed, and the request is
    /// made again; `Err` the one to end with now.
    ///
    /// - Before the instance has ever listed the terms and campuses Rutgers
    ///   offers, it refuses every term and campus (INVALID_FILTER, or
    ///   CATALOG_NOT_READY without a campus): that listing is waited for,
    ///   and DISCOVERY_NOT_READY reported.
    /// - SEARCH_DATA_NOT_READY is waited for, unless one of its targets is
    ///   of a term the instance prepares only once it is pulled and nothing
    ///   is downloading it: TERM_NOT_PULLED, at once.
    /// - CATALOG_NOT_READY for a term outside the window, or one Rutgers has
    ///   not published, which the listing has no campus for: TERM_NOT_OFFERED,
    ///   at once. For any other term it is waited for.
    ///
    /// When the service status cannot be read, the answer is taken as it is:
    /// a not-ready answer is waited for, and a refusal ends the command.
    fn judge(
        &mut self,
        error: CliError,
        term: &TermId,
        progress: &mut Progress<'_>,
    ) -> Result<CliError, CliError> {
        let code = match error.code() {
            ErrorCode::Shared(
                code @ (ApiErrorCode::SearchDataNotReady
                | ApiErrorCode::CatalogNotReady
                | ApiErrorCode::InvalidFilter),
            ) => code,
            _ => return Err(error),
        };
        let refusal = code == ApiErrorCode::InvalidFilter;
        progress.note(format_args!(
            "the instance answered {}; reading its service status",
            error.code_name()
        ));
        let Ok(status) = self.service_status(progress) else {
            return if refusal { Err(error) } else { Ok(error) };
        };
        let unlisted = status.discovery.availability
            == CatalogDiscoveryAvailability::UnavailableNoFirstSuccess;
        match code {
            ApiErrorCode::SearchDataNotReady => {
                let waiting = awaiting_pull(&status, &error.not_ready_targets());
                if waiting.is_empty() {
                    Ok(error)
                } else {
                    Err(term_not_pulled(&status, &waiting))
                }
            }
            _ if unlisted => Ok(discovery_not_ready(&status)),
            ApiErrorCode::CatalogNotReady => match term_offer(&status, term) {
                TermOffer::InWindow => Ok(error),
                offer => Err(term_not_offered(&status, term, offer)),
            },
            _ => Err(error),
        }
    }

    /// The moment the answers are judged at: freshness flags are computed
    /// against it, and `meta.evaluatedAt` reports it.
    pub(super) fn evaluate_at(&mut self, at: OffsetDateTime) {
        self.evaluated_at = Some(at);
    }

    pub(super) fn evaluate(&mut self) -> OffsetDateTime {
        let now = OffsetDateTime::now_utc().truncate_to_millisecond();
        self.evaluated_at = Some(now);
        now
    }
}

/// Reaches the instance -- starting one unless `--no-start` -- runs `work`
/// against it, and answers with what `work` returned, the instance used,
/// its warnings and the view.
pub(super) fn respond<F>(
    invocation: &Invocation<'_>,
    progress: &mut Progress<'_>,
    work: F,
) -> Response
where
    F: FnOnce(&mut Query<'_, '_>, &mut Progress<'_>) -> Result<Payload, CliError>,
{
    let args = &invocation.args;
    let mut response = reach_and_run(invocation, progress, work);
    response.view = args.accepts("--view").then(|| args.choice("--view"));
    if !args.values("--location").is_empty()
        && matches!(
            args.values("--location-mode").as_slice(),
            [crate::cli::args::Value::Enum("any-meeting")]
        )
    {
        response.warnings.push(crate::cli::output::Warning {code:"LOCATION_MODE_EVALUATED_AS_ALL_REQUIRED",message:"The request carries ANY_MEETING. The local engine evaluates every required in-person meeting.".into()});
    }
    response
}

fn reach_and_run<F>(invocation: &Invocation<'_>, progress: &mut Progress<'_>, work: F) -> Response
where
    F: FnOnce(&mut Query<'_, '_>, &mut Progress<'_>) -> Result<Payload, CliError>,
{
    let args = &invocation.args;
    let start = (!args.flag("--no-start")).then(|| StartPlan {
        timeout: args.duration("--start-timeout"),
        idle_exit: LocalHeadlessIdleExit::default(),
    });
    let mut reach = match Reach::new(invocation.package, invocation.deadline(), start) {
        Ok(reach) => reach,
        Err(error) => return Response::failure(error),
    };
    if let Err(error) = progress.check_cancelled() {
        return Response::failure(error);
    }
    let instance = match reach.running_instance(progress) {
        Ok(instance) => instance,
        Err(error) => return Response::failure(error),
    };
    // A watch stays bound to the instance it discovered. Reconnection and
    // cleanup must never launch a replacement after that instance exits.
    let same_instance_only =
        args.spec().words[0] == "watch" || args.spec().id == crate::cli::spec::CommandId::TermsPull;
    if same_instance_only {
        reach.disable_launch();
    }
    let mut query = Query {
        client: InstanceClient::new(&mut reach, instance),
        policy: RetryPolicy {
            wait_ready: args.duration("--wait-ready"),
            // Watch mutations carry a stable receipt ID on every transport retry.
            resend_after_transport_failure: true,
            same_instance_only,
        },
        deadline: invocation.deadline(),
        window: None,
        evaluated_at: None,
    };
    let result = work(&mut query, progress);
    let Query {
        client,
        evaluated_at,
        ..
    } = query;
    let instance = client.into_instance();
    let mut response = match result {
        Ok(payload) => Response::success(payload),
        Err(error) => Response::failure(error),
    };
    response.instance = Some(instance.meta(reach.launched()));
    response.warnings = instance.warnings();
    response.evaluated_at = evaluated_at;
    response
}

/// Whether the command asked for the full view.
pub(super) fn full_view(args: &ParsedArgs) -> bool {
    args.choice("--view") == "full"
}

/// The answer to a command line refused before an instance was reached.
pub(super) fn refuse(args: &ParsedArgs, error: CliError) -> Response {
    let mut response = Response::failure(error);
    response.view = args.accepts("--view").then(|| args.choice("--view"));
    response
}

/// The term filters are checked with before the real one is known: the one
/// given, or a stand-in when it is to be read from the instance.
pub(super) fn checking_term(term: &TermArg) -> TermId {
    match term {
        TermArg::Id(id) => id.clone(),
        TermArg::Current | TermArg::Next => stand_in_term(),
    }
}

/// The filters of a search as the command line gives them, waiting for the
/// term, which may need the instance to resolve.
#[derive(Clone, Debug)]
pub(super) struct FilterDraft {
    term: TermArg,
    input: FilterValuesInputV1,
}

/// The term the filters are checked with before the real one is known; the
/// checks do not depend on it.
fn stand_in_term() -> TermId {
    TermId::try_from("0").expect("0 is a contract term ID")
}

fn tokens(args: &ParsedArgs, name: &str) -> Result<Vec<FilterTokenV1>, CliError> {
    args.texts(name)
        .into_iter()
        .map(|text| {
            FilterTokenV1::try_from(text.as_str())
                .map_err(|error| usage(name, format!("{name} {text:?} is not accepted: {error}")))
        })
        .collect()
}

impl FilterDraft {
    /// Reads every filter option of `args` and checks the filters they make.
    pub(super) fn from_args(args: &ParsedArgs) -> Result<Self, CliError> {
        let mut input = FilterValuesInputV1::for_term(stand_in_term());
        input.campuses = args.campuses("--campus");
        input.subjects = args
            .texts("--subject")
            .into_iter()
            .map(|text| {
                CatalogSubjectCode::try_from(text.as_str()).map_err(|error| {
                    usage(
                        "--subject",
                        format!("--subject {text:?} is not accepted: {error}"),
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        let words: Vec<String> = args
            .texts("--keyword")
            .iter()
            .flat_map(|text| text.split_whitespace().map(str::to_owned))
            .collect();
        if !words.is_empty() {
            input.text = Some(
                FilterSearchTextV1::try_from_keywords(&words).map_err(|error| {
                    usage("--keyword", format!("--keyword is not accepted: {error}"))
                })?,
            );
        }
        input.course_number_bands = args
            .integers("--course-number-band")
            .into_iter()
            .map(|band| {
                u32::try_from(band).map_err(|_| {
                    usage(
                        "--course-number-band",
                        format!("--course-number-band {band} is too large"),
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        input.levels = tokens(args, "--level")?;
        input.credits = args.credits("--credits");
        input.core = CoreFilterV1 {
            codes: tokens(args, "--core")?,
            mode: match args.choice("--core-mode") {
                "all" => FilterSetModeV1::All,
                _ => FilterSetModeV1::Any,
            },
        };
        input.prerequisite = match args.choice("--prerequisite") {
            "has" => PrerequisiteFilterV1::Has,
            "none-reported" => PrerequisiteFilterV1::NoneReported,
            _ => PrerequisiteFilterV1::Any,
        };
        input.section_indexes = args
            .texts("--index")
            .into_iter()
            .map(|text| {
                SectionIndex::try_from(text.as_str()).map_err(|_| {
                    usage(
                        "--index",
                        format!("--index {text:?} is not five digits, such as 09223"),
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        input.open_statuses = args
            .choices("--open-status")
            .into_iter()
            .map(|state| match state {
                "open" => LiveOpenStateV1::Open,
                "closed" => LiveOpenStateV1::Closed,
                _ => LiveOpenStateV1::Unknown,
            })
            .collect();
        input.modalities = args
            .choices("--modality")
            .into_iter()
            .map(|modality| match modality {
                "online" => UserModalityV3::Online,
                "hybrid" => UserModalityV3::Hybrid,
                _ => UserModalityV3::OnCampusOrInPerson,
            })
            .collect();
        input.synchronicities = args
            .choices("--sync")
            .into_iter()
            .map(|sync| match sync {
                "async" => UserSynchronicityV3::Async,
                "mixed" => UserSynchronicityV3::Mixed,
                _ => UserSynchronicityV3::Sync,
            })
            .collect();
        input.instructors = tokens(args, "--instructor")?;
        input.availability = args.windows("--available");
        input.meeting_locations = MeetingLocationFilterV2 {
            locations: tokens(args, "--location")?,
            mode: match args.choice("--location-mode") {
                "all-required-meetings" => {
                    bcsp_contracts::MeetingLocationMatchModeV2::AllRequiredMeetings
                }
                _ => bcsp_contracts::MeetingLocationMatchModeV2::AnyMeeting,
            },
        };
        input.exam_codes = tokens(args, "--exam")?;
        input.permission = match args.choice("--permission") {
            "required" => PermissionFilterV1::Required,
            "not-required" => PermissionFilterV1::NotRequired,
            _ => PermissionFilterV1::Any,
        };
        let incomplete = args.choices("--include-incomplete");
        input.include_incomplete = IncludeIncompleteV3 {
            prerequisite: incomplete.contains(&"prerequisite"),
            modality: incomplete.contains(&"modality"),
            synchronicity: incomplete.contains(&"synchronicity"),
        };
        let draft = Self {
            term: args.term("--term"),
            input,
        };
        draft.filters(stand_in_term())?;
        Ok(draft)
    }

    pub(super) const fn term(&self) -> &TermArg {
        &self.term
    }

    /// The filters of term `term`, normalized and checked as the contract
    /// does it.
    pub(super) fn filters(&self, term: TermId) -> Result<FilterRequestV1, CliError> {
        let mut input = self.input.clone();
        input.term = term;
        NormalizedFilterValuesV1::try_new(input)
            .map(FilterRequestV1::new)
            .map_err(|error| self.refusal(error))
    }

    /// The usage error for filters the contract refuses, naming the option
    /// at fault when one is.
    fn refusal(&self, error: FilterValueError) -> CliError {
        let input = &self.input;
        let counts = [
            (
                "--campus",
                input.campuses.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--subject",
                input.subjects.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--course-number-band",
                input.course_number_bands.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            ("--level", input.levels.len(), MAX_FILTER_VALUES_PER_FIELD),
            (
                "--core",
                input.core.codes.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--index",
                input.section_indexes.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--open-status",
                input.open_statuses.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--modality",
                input.modalities.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--sync",
                input.synchronicities.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--instructor",
                input.instructors.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--location",
                input.meeting_locations.locations.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--exam",
                input.exam_codes.len(),
                MAX_FILTER_VALUES_PER_FIELD,
            ),
            (
                "--available",
                input.availability.len(),
                MAX_AVAILABILITY_WINDOWS,
            ),
        ];
        let message = format!("the filters are not accepted: {error}");
        match error {
            FilterValueError::InvalidCourseNumberBand => usage("--course-number-band", message),
            FilterValueError::TooManyFieldValues => {
                match counts.iter().find(|(_, count, limit)| count > limit) {
                    Some((name, _, limit)) => usage(
                        name,
                        format!("{name} may be given at most {limit} different values"),
                    ),
                    None => CliError::cli(CliErrorCode::UsageError, message),
                }
            }
            _ => CliError::cli(CliErrorCode::UsageError, message),
        }
    }
}

/// `--page` and `--page-size`, checked as the contract does it.
pub(super) fn page(args: &ParsedArgs) -> Result<PageRequestV1, CliError> {
    let page = args.integer("--page");
    let size = args.integer("--page-size");
    let page_number =
        u32::try_from(page).map_err(|_| usage("--page", format!("--page {page} is too large")))?;
    let page_size = u16::try_from(size)
        .map_err(|_| usage("--page-size", format!("--page-size {size} is too large")))?;
    PageRequestV1::try_new(page_number, page_size).map_err(|error| {
        usage(
            if page == 0 { "--page" } else { "--page-size" },
            format!("the page is not accepted: {error}"),
        )
    })
}

fn direction(sort: &str) -> SortDirectionV1 {
    if sort.ends_with(":desc") {
        SortDirectionV1::Descending
    } else {
        SortDirectionV1::Ascending
    }
}

/// `--sort` of `courses search`.
pub(super) fn course_sort(args: &ParsedArgs) -> CourseSortV1 {
    let sort = args.choice("--sort");
    CourseSortV1 {
        field: match sort.split_once(':').map_or(sort, |(field, _)| field) {
            "course" => CourseSortFieldV1::CourseIdentifier,
            "title" => CourseSortFieldV1::Title,
            _ => CourseSortFieldV1::Relevance,
        },
        direction: direction(sort),
    }
}

/// `--sort` of `sections search`.
pub(super) fn section_sort(args: &ParsedArgs) -> SectionSortV1 {
    let sort = args.choice("--sort");
    SectionSortV1 {
        field: match sort.split_once(':').map_or(sort, |(field, _)| field) {
            "number" => SectionSortFieldV1::SectionNumber,
            "course" => SectionSortFieldV1::CourseIdentifier,
            "open" => SectionSortFieldV1::OpenStatus,
            _ => SectionSortFieldV1::SectionIndex,
        },
        direction: direction(sort),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use bcsp_contracts::{
        CatalogDiscoveryStatusV1, ServiceAutomaticTermSummaryV2, ServiceLevelV1, ServiceRuntimeV1,
        ServiceSnapshotAvailabilityV2, ServiceVisibleTermV2,
    };
    use time::macros::datetime;

    use super::*;
    use crate::cli::output::ExitStatus;

    fn term(text: &str) -> TermId {
        TermId::try_from(text).unwrap()
    }

    fn target(term: &str, campus: &str) -> TermCampusKey {
        TermCampusKey::try_new(term, campus).unwrap()
    }

    fn entry(
        key: TermCampusKey,
        usable: bool,
        work_state: ServiceWorkStateV2,
        retry_due: bool,
    ) -> ServiceTargetStatusV2 {
        ServiceTargetStatusV2 {
            target: key,
            primary: false,
            snapshot_availability: if usable {
                ServiceSnapshotAvailabilityV2::Ready
            } else {
                ServiceSnapshotAvailabilityV2::Unrequested
            },
            work_state,
            stage: None,
            usable,
            catalog_content_version: None,
            last_complete_at: None,
            next_retry_at: retry_due.then_some(datetime!(2026-11-20 12:00 UTC)),
            error: None,
        }
    }

    /// Fall 2026 with two historical terms and an unpublished spring at offset 2.
    pub(in crate::cli) fn status() -> ServiceStatusV2 {
        let visible = |text: &str, offset: i8, publication| ServiceVisibleTermV2 {
            term: term(text),
            relative_offset: offset,
            publication,
            auto_managed: matches!(offset, 0..=2),
            manual_pull_allowed: !matches!(offset, 0..=2),
            watchable: matches!(offset, 0..=2),
        };
        ServiceStatusV2 {
            contract_version: 2,
            observed_at: datetime!(2026-11-20 12:00 UTC),
            runtime: ServiceRuntimeV1::Local,
            level: ServiceLevelV1::PartiallyReady,
            discovery: CatalogDiscoveryStatusV1 {
                availability: CatalogDiscoveryAvailability::Current,
                latest_attempt: None,
                last_success: None,
                is_stale: false,
                error: None,
            },
            term_window: ServiceTermWindowV2 {
                current_term: term("92026"),
                next_term: term("02027"),
                visible_terms: vec![
                    visible("12026", -2, ServiceTermPublicationV2::Published),
                    visible("72026", -1, ServiceTermPublicationV2::Published),
                    visible("92026", 0, ServiceTermPublicationV2::Published),
                    visible("02027", 1, ServiceTermPublicationV2::Published),
                    visible("12027", 2, ServiceTermPublicationV2::Unpublished),
                ],
            },
            automatic_term_summaries: ["92026", "02027", "12027"]
                .into_iter()
                .map(|id| ServiceAutomaticTermSummaryV2 {
                    term: term(id),
                    ready_target_count: u64::from(id == "92026"),
                    total_target_count: 3,
                })
                .collect(),
            operations: Vec::new(),
            targets: vec![
                entry(
                    target("12026", "NB"),
                    false,
                    ServiceWorkStateV2::RetryWait,
                    false,
                ),
                entry(
                    target("72026", "NB"),
                    false,
                    ServiceWorkStateV2::Idle,
                    false,
                ),
                entry(
                    target("72026", "NK"),
                    false,
                    ServiceWorkStateV2::Running,
                    false,
                ),
                entry(
                    target("72026", "CM"),
                    false,
                    ServiceWorkStateV2::RetryWait,
                    true,
                ),
                entry(target("92026", "NB"), true, ServiceWorkStateV2::Idle, false),
                entry(
                    target("02027", "NB"),
                    false,
                    ServiceWorkStateV2::Idle,
                    false,
                ),
                entry(
                    target("12027", "NB"),
                    false,
                    ServiceWorkStateV2::RetryWait,
                    false,
                ),
            ],
            issues: Vec::new(),
        }
    }

    #[test]
    fn only_a_target_of_a_pulled_term_with_nothing_downloading_it_awaits_a_pull() {
        let status = status();
        // Not prepared by the instance itself, not usable, and idle: a pull
        // is what it waits for; so does one whose retries have ended.
        assert_eq!(
            awaiting_pull(&status, &[target("72026", "NB"), target("12026", "NB")]),
            [target("72026", "NB"), target("12026", "NB")]
        );
        // Being downloaded, or with a retry due: waiting can help.
        assert!(awaiting_pull(&status, &[target("72026", "NK"), target("72026", "CM")]).is_empty());
        // An automatic term never needs a pull, even after retries end.
        assert!(
            awaiting_pull(
                &status,
                &[
                    target("92026", "NB"),
                    target("02027", "NB"),
                    target("12027", "NB")
                ]
            )
            .is_empty()
        );
        // A target the status does not list, or of a term outside the
        // window, is not judged to wait for a pull.
        assert!(awaiting_pull(&status, &[target("72026", "XX"), target("92020", "NB")]).is_empty());

        let error = term_not_pulled(&status, &[target("72026", "NB")]);
        assert_eq!(error.code_name(), "TERM_NOT_PULLED");
        assert_eq!(error.exit(), ExitStatus::Rejected);
        assert!(!error.retryable());
        assert_eq!(
            error.details(),
            [
                serde_json::json!({
                    "kind": "TERM",
                    "term": "72026",
                    "inTermWindow": true,
                    "publication": "PUBLISHED",
                    "autoManaged": false,
                    "manualPullAllowed": true,
                }),
                serde_json::json!({
                    "kind": "TARGET_NOT_READY",
                    "target": { "term": "72026", "campus": "NB" },
                }),
            ]
        );
    }

    #[test]
    fn a_term_outside_the_window_or_unpublished_is_not_offered() {
        let status = status();
        assert_eq!(
            term_offer(&status, &term("92020")),
            TermOffer::OutsideWindow
        );
        assert_eq!(term_offer(&status, &term("12027")), TermOffer::Unpublished);
        assert_eq!(term_offer(&status, &term("92026")), TermOffer::InWindow);
        assert_eq!(term_offer(&status, &term("72026")), TermOffer::InWindow);

        let outside = term_not_offered(&status, &term("92020"), TermOffer::OutsideWindow);
        assert_eq!(outside.code_name(), "TERM_NOT_OFFERED");
        assert_eq!(outside.exit(), ExitStatus::Rejected);
        assert!(!outside.retryable());
        assert_eq!(
            outside.details(),
            [
                serde_json::json!({ "kind": "ARGUMENT", "name": "--term" }),
                serde_json::json!({ "kind": "TERM", "term": "92020", "inTermWindow": false }),
            ]
        );
        let unpublished = term_not_offered(&status, &term("12027"), TermOffer::Unpublished);
        assert_eq!(unpublished.details()[1]["publication"], "UNPUBLISHED");
    }

    #[test]
    fn an_unlisted_instance_is_reported_with_its_discovery_status() {
        let mut status = status();
        status.discovery.availability = CatalogDiscoveryAvailability::UnavailableNoFirstSuccess;
        let error = discovery_not_ready(&status);
        assert_eq!(error.code_name(), "DISCOVERY_NOT_READY");
        assert_eq!(error.exit(), ExitStatus::Unavailable);
        assert!(error.retryable());
        assert_eq!(
            error.details(),
            [serde_json::json!({
                "kind": "DISCOVERY",
                "availability": "UNAVAILABLE_NO_FIRST_SUCCESS",
                "errorCode": null,
            })]
        );
    }
}
