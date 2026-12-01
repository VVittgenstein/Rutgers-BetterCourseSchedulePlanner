//! The summary view of the query commands: what a caller needs from an
//! instance's answer, without match explanations, filter evidence or the
//! knowledge wrappers of catalog fields.
//!
//! A catalog field whose value the instance does not know is written as null
//! and named in the `unknownFields` of the object that holds it; an object
//! without `unknownFields` of its own, such as `open` or `permission`, has
//! its unknown fields named with their path in the object around it, as
//! `open.observedAt`. A field the source states is empty or absent is null
//! too, but known, and not named. An enumerated value such as a modality of
//! `UNKNOWN` is the source's own statement that it does not know, and is
//! kept as it is.
//! Every open status keeps the time it was observed, the time it counts as
//! fresh until, its uncertainty and its source, and adds whether it is still
//! fresh at `meta.evaluatedAt`; nothing is turned into a bare open flag.
//!
//! The full view is the instance's `data` decoded as its contract type and
//! written again by that type, so it is the instance's answer as it sent it.

use bcsp_contracts::{
    CampusCode, CatalogDiagnosticCode, CatalogDiscoveryAvailability, CatalogDiscoveryResponseV1,
    CatalogFieldKnowledge, CatalogFieldPresence, CatalogModality, CatalogOccurrenceKind,
    CatalogPrerequisiteState, CatalogSynchronicity, CatalogTimeKnowledgeV1, CourseDetailResponseV1,
    CourseGroupKey, CourseQueryResponseV1, FilterOptionV2, FilterOptionsFieldV2,
    FilterOptionsResponseV2, LiveOpenEvidenceV1, LiveOpenStateV1, MatchExplanation, MatchOutcome,
    MatchReasonCode, NormalizedCourseVariantV1, NormalizedOccurrenceV1, NormalizedSectionV1,
    OpenBatchStatusV1, OpenFreshnessState, OpenFreshnessV1, OpenSectionStatusV1, OpenState,
    OpenUncertaintyReason, PageInfoV1, SectionDetailResponseV1, SectionKey, SectionQueryItemV1,
    SectionQueryResponseV1, ServiceIssueComponentV1, ServiceIssueRecoveryV1,
    ServiceIssueSeverityV1, ServiceLevelV1, ServiceOperationStageV2, ServiceSnapshotAvailabilityV2,
    ServiceStatusV2, ServiceTermPublicationV2, ServiceWorkStateV2, TermCampusKey, TermId, TraceId,
};
use serde::Serialize;
use time::OffsetDateTime;

use super::input::{clock, day_name, term_label};
use super::output::{ListData, SizeTruncation};

/// The names of the fields of one object whose value is not known; their
/// values are null.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub(crate) struct UnknownFields(Vec<&'static str>);

impl UnknownFields {
    fn mark(&mut self, name: &'static str) {
        if !self.0.contains(&name) {
            self.0.push(name);
        }
    }

    /// The value of a catalog field: a present value, null for one the
    /// source states is empty or absent, and null named here for one not
    /// known.
    fn known<T: Clone>(
        &mut self,
        name: &'static str,
        field: &CatalogFieldKnowledge<T>,
    ) -> Option<T> {
        match field {
            CatalogFieldKnowledge::Known {
                presence: CatalogFieldPresence::Present { value },
            } => Some(value.clone()),
            CatalogFieldKnowledge::Known { .. } => None,
            CatalogFieldKnowledge::Unknown { .. } => {
                self.mark(name);
                None
            }
        }
    }

    /// `value`, named here when it is missing.
    fn present<T>(&mut self, name: &'static str, value: Option<T>) -> Option<T> {
        if value.is_none() {
            self.mark(name);
        }
        value
    }

    #[cfg(test)]
    pub(crate) fn names(&self) -> &[&'static str] {
        &self.0
    }
}

fn target_text(target: &TermCampusKey) -> String {
    format!("{}/{}", target.term(), target.campus())
}

fn course_text(key: &CourseGroupKey) -> String {
    format!("{}/{}/{}", key.term(), key.campus(), key.course_string())
}

/// Whether evidence fresh until `fresh_until` is still fresh at `at`.
fn fresh_at(fresh_until: Option<OffsetDateTime>, at: OffsetDateTime) -> bool {
    fresh_until.is_some_and(|until| until > at)
}

/// Where an open status comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum OpenSource {
    /// The evidence the query snapshot carries with a search or detail.
    Query,
    /// The open-seat record of a term and campus.
    OpenStatus,
}

/// The open status of a section in a search or detail.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueryOpen {
    state: LiveOpenStateV1,
    #[serde(with = "time::serde::rfc3339::option")]
    observed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    fresh_until: Option<OffsetDateTime>,
    uncertainty: Option<MatchReasonCode>,
    fresh_at_evaluation: bool,
    source: OpenSource,
}

fn query_open(
    evidence: &LiveOpenEvidenceV1,
    at: OffsetDateTime,
    unknown: &mut UnknownFields,
) -> QueryOpen {
    QueryOpen {
        state: evidence.state,
        observed_at: unknown.present("open.observedAt", evidence.observed_at),
        fresh_until: unknown.present("open.freshUntil", evidence.fresh_until),
        uncertainty: evidence.uncertainty,
        fresh_at_evaluation: fresh_at(evidence.fresh_until, at),
        source: OpenSource::Query,
    }
}

/// The open status of a section from the open-seat record, with that
/// record's freshness and the age of its observation.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StatusOpen {
    state: OpenState,
    #[serde(with = "time::serde::rfc3339::option")]
    observed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    fresh_until: Option<OffsetDateTime>,
    uncertainty: Option<OpenUncertaintyReason>,
    fresh_at_evaluation: bool,
    source: OpenSource,
    freshness: OpenFreshnessState,
    last_known_good_age_seconds: Option<u64>,
    /// Whole seconds from the observation to `meta.evaluatedAt`.
    age_seconds: Option<i64>,
}

fn status_open(
    status: &OpenSectionStatusV1,
    at: OffsetDateTime,
    unknown: &mut UnknownFields,
) -> StatusOpen {
    let freshness = &status.freshness;
    StatusOpen {
        state: status.state,
        observed_at: unknown.present("open.observedAt", freshness.observed_at),
        fresh_until: unknown.present("open.freshUntil", freshness.fresh_until),
        uncertainty: freshness.uncertainty,
        fresh_at_evaluation: fresh_at(freshness.fresh_until, at),
        source: OpenSource::OpenStatus,
        freshness: freshness.state,
        last_known_good_age_seconds: unknown.present(
            "open.lastKnownGoodAgeSeconds",
            freshness.last_known_good_age_seconds,
        ),
        age_seconds: unknown.present(
            "open.ageSeconds",
            freshness
                .observed_at
                .map(|observed| (at - observed).whole_seconds()),
        ),
    }
}

/// Whether a result met every filter, or stays in only because some of its
/// data is not known.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MatchSummary {
    outcome: MatchOutcome,
    /// The filters whose data is not known, as stable filter IDs.
    uncertain_filters: Vec<String>,
}

fn match_summary(explanation: &MatchExplanation) -> MatchSummary {
    let mut filters: Vec<String> = Vec::new();
    for reason in explanation.reasons() {
        let field = reason.field().as_str();
        if !reason.code().is_known_mismatch() && !filters.iter().any(|seen| seen == field) {
            filters.push(field.to_owned());
        }
    }
    MatchSummary {
        outcome: explanation.outcome(),
        uncertain_filters: filters,
    }
}

/// One meeting of a section.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Meeting {
    /// MON to SUN, as `--available` takes them; a code the source uses that
    /// is not a weekday is kept as it is.
    days: Option<Vec<String>>,
    start: Option<String>,
    end: Option<String>,
    kind: CatalogOccurrenceKind,
    modality: Option<CatalogModality>,
    campus: Option<String>,
    building: Option<String>,
    room: Option<String>,
    unknown_fields: UnknownFields,
}

fn meeting(occurrence: &NormalizedOccurrenceV1) -> Meeting {
    let mut unknown = UnknownFields::default();
    let days = unknown.known("days", &occurrence.days).map(|days| {
        days.iter()
            .map(|code| day_name(code).map_or_else(|| code.clone(), str::to_owned))
            .collect()
    });
    let (start, end) = match occurrence.time {
        CatalogTimeKnowledgeV1::Known {
            start_minute,
            end_minute,
        } => (Some(clock(start_minute)), Some(clock(end_minute))),
        _ => {
            unknown.mark("start");
            unknown.mark("end");
            (None, None)
        }
    };
    Meeting {
        days,
        start,
        end,
        kind: occurrence.kind,
        modality: unknown.known("modality", &occurrence.modality),
        campus: unknown.known("campus", &occurrence.campus),
        building: unknown.known("building", &occurrence.building),
        room: unknown.known("room", &occurrence.room),
        unknown_fields: unknown,
    }
}

/// The meetings of `section`; null when the instance does not know which
/// meetings it has.
fn meetings(
    section: &NormalizedSectionV1,
    occurrences: &[NormalizedOccurrenceV1],
    unknown: &mut UnknownFields,
) -> Option<Vec<Meeting>> {
    match section.occurrence_keys {
        CatalogFieldKnowledge::Unknown { .. } => {
            unknown.mark("meetings");
            None
        }
        CatalogFieldKnowledge::Known { .. } => Some(occurrences.iter().map(meeting).collect()),
    }
}

// ---------------------------------------------------------------------------
// service status
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceSummary {
    #[serde(with = "time::serde::rfc3339")]
    observed_at: OffsetDateTime,
    level: ServiceLevelV1,
    discovery: DiscoverySummary,
    term_window: TermWindowSummary,
    targets: Vec<TargetSummary>,
    issues: Vec<IssueSummary>,
}

/// Whether the instance has listed the terms and campuses it offers. Until
/// its first listing succeeds, availability is UNAVAILABLE_NO_FIRST_SUCCESS
/// and every request naming a campus is refused as INVALID_FILTER.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoverySummary {
    availability: CatalogDiscoveryAvailability,
    /// Null when no listing has succeeded yet, which is known.
    #[serde(with = "time::serde::rfc3339::option")]
    last_success_at: Option<OffsetDateTime>,
    /// Null when the latest listing did not fail.
    error_code: Option<CatalogDiagnosticCode>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TermWindowSummary {
    current_term: TermId,
    next_term: TermId,
    visible_terms: Vec<VisibleTermSummary>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VisibleTermSummary {
    term: TermId,
    label: Option<String>,
    relative_offset: i8,
    publication: ServiceTermPublicationV2,
    auto_managed: bool,
    manual_pull_allowed: bool,
    watchable: bool,
    unknown_fields: UnknownFields,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetSummary {
    target: String,
    usable: bool,
    snapshot_availability: ServiceSnapshotAvailabilityV2,
    work_state: ServiceWorkStateV2,
    stage: Option<ServiceOperationStageV2>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_complete_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    next_retry_at: Option<OffsetDateTime>,
    error_code: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct IssueSummary {
    component: ServiceIssueComponentV1,
    target: Option<String>,
    code: String,
    severity: ServiceIssueSeverityV1,
    recovery: ServiceIssueRecoveryV1,
    #[serde(with = "time::serde::rfc3339::option")]
    retry_at: Option<OffsetDateTime>,
}

pub(crate) fn service(status: &ServiceStatusV2) -> ServiceSummary {
    ServiceSummary {
        observed_at: status.observed_at,
        level: status.level,
        discovery: DiscoverySummary {
            availability: status.discovery.availability,
            last_success_at: status
                .discovery
                .last_success
                .as_ref()
                .map(|point| point.observed_at),
            error_code: status
                .discovery
                .error
                .as_ref()
                .map(|error| error.code.clone()),
        },
        term_window: TermWindowSummary {
            current_term: status.term_window.current_term.clone(),
            next_term: status.term_window.next_term.clone(),
            visible_terms: status
                .term_window
                .visible_terms
                .iter()
                .map(|term| {
                    let mut unknown = UnknownFields::default();
                    VisibleTermSummary {
                        term: term.term.clone(),
                        label: unknown.present("label", term_label(&term.term)),
                        relative_offset: term.relative_offset,
                        publication: term.publication,
                        auto_managed: term.auto_managed,
                        manual_pull_allowed: term.manual_pull_allowed,
                        watchable: term.watchable,
                        unknown_fields: unknown,
                    }
                })
                .collect(),
        },
        targets: status
            .targets
            .iter()
            .map(|target| TargetSummary {
                target: target_text(&target.target),
                usable: target.usable,
                snapshot_availability: target.snapshot_availability,
                work_state: target.work_state,
                stage: target.stage,
                last_complete_at: target.last_complete_at,
                next_retry_at: target.next_retry_at,
                error_code: target.error.as_ref().map(|error| error.code.clone()),
            })
            .collect(),
        issues: status
            .issues
            .iter()
            .map(|issue| IssueSummary {
                component: issue.component,
                target: issue.target.as_ref().map(target_text),
                code: issue.code.clone(),
                severity: issue.severity,
                recovery: issue.recovery,
                retry_at: issue.retry_at,
            })
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// catalog subjects and catalog core-codes
// ---------------------------------------------------------------------------

/// Whether `query` is empty or contained in `code` or `name`, ignoring case.
fn contains(query: Option<&str>, code: &str, name: Option<&str>) -> bool {
    let Some(query) = query.map(str::to_lowercase) else {
        return true;
    };
    code.to_lowercase().contains(&query)
        || name.is_some_and(|name| name.to_lowercase().contains(&query))
}

/// The targets of `checked`, the ones the instance accepted as ready, whose
/// dictionaries `discovery` holds, in that order.
///
/// The instance lists one core code dictionary for each target whose course
/// data is ready and that its latest listing of terms and campuses offers,
/// even an empty one, and subjects for the same targets. A target accepted
/// on its course data alone, after Rutgers stopped listing it, has no
/// dictionary, so the lists do not cover it and its campus is left out.
fn covered(
    discovery: &CatalogDiscoveryResponseV1,
    checked: &[TermCampusKey],
) -> Vec<TermCampusKey> {
    let mut covered: Vec<TermCampusKey> = Vec::new();
    for target in checked {
        if !covered.contains(target)
            && discovery
                .core_code_dictionaries
                .iter()
                .any(|dictionary| &dictionary.target == target)
        {
            covered.push(target.clone());
        }
    }
    covered
}

fn campuses_of(targets: &[TermCampusKey]) -> Vec<CampusCode> {
    targets
        .iter()
        .map(|target| target.campus().clone())
        .collect()
}

/// [`ListData`] for a summary whose one list is its field `$items`, beside
/// a `truncated` field.
macro_rules! list_data {
    ($summary:ty, $items:ident) => {
        impl ListData for $summary {
            fn len(&self) -> usize {
                self.$items.len()
            }

            fn first(&self, keep: usize) -> Self {
                Self {
                    $items: self.$items[..keep].to_vec(),
                    truncated: Some(SizeTruncation::new(keep, self.$items.len())),
                    ..self.clone()
                }
            }
        }
    };
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SubjectList {
    term: TermId,
    campuses: Vec<CampusCode>,
    items: Vec<SubjectItem>,
    more_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<SizeTruncation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SubjectItem {
    campus: CampusCode,
    code: String,
    label: Option<String>,
    unknown_fields: UnknownFields,
}

/// The subjects of the `checked` targets of `term` that `discovery` covers.
pub(crate) fn subjects(
    discovery: &CatalogDiscoveryResponseV1,
    term: &TermId,
    checked: &[TermCampusKey],
    query: Option<&str>,
    limit: usize,
) -> SubjectList {
    let targets = covered(discovery, checked);
    let matched: Vec<SubjectItem> = discovery
        .subjects
        .iter()
        .filter(|subject| targets.contains(&subject.target))
        .filter_map(|subject| {
            let mut unknown = UnknownFields::default();
            let label = unknown.known("label", &subject.label);
            contains(query, subject.code.as_str(), label.as_deref()).then(|| SubjectItem {
                campus: subject.target.campus().clone(),
                code: subject.code.as_str().to_owned(),
                label,
                unknown_fields: unknown,
            })
        })
        .collect();
    let more_available = matched.len() > limit;
    SubjectList {
        term: term.clone(),
        campuses: campuses_of(&targets),
        items: matched.into_iter().take(limit).collect(),
        more_available,
        truncated: None,
    }
}

list_data!(SubjectList, items);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CoreCodeList {
    term: TermId,
    campuses: Vec<CampusCode>,
    items: Vec<CoreCodeItem>,
    more_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<SizeTruncation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CoreCodeItem {
    code: String,
    description: Option<String>,
    /// The campuses whose dictionary has this code with this description.
    campuses: Vec<CampusCode>,
    unknown_fields: UnknownFields,
}

/// The core codes of the `checked` targets of `term` that `discovery`
/// covers.
pub(crate) fn core_codes(
    discovery: &CatalogDiscoveryResponseV1,
    term: &TermId,
    checked: &[TermCampusKey],
    query: Option<&str>,
    limit: usize,
) -> CoreCodeList {
    let targets = covered(discovery, checked);
    let mut items: Vec<CoreCodeItem> = Vec::new();
    for dictionary in discovery
        .core_code_dictionaries
        .iter()
        .filter(|dictionary| targets.contains(&dictionary.target))
    {
        for option in &dictionary.options {
            let mut unknown = UnknownFields::default();
            let description = unknown.known("description", &option.description);
            let campus = dictionary.target.campus();
            match items.iter_mut().find(|item| {
                item.code == option.code
                    && item.description == description
                    && item.unknown_fields == unknown
            }) {
                Some(item) => {
                    if !item.campuses.contains(campus) {
                        item.campuses.push(campus.clone());
                    }
                }
                None => items.push(CoreCodeItem {
                    code: option.code.clone(),
                    description,
                    campuses: vec![campus.clone()],
                    unknown_fields: unknown,
                }),
            }
        }
    }
    items.retain(|item| contains(query, &item.code, item.description.as_deref()));
    let more_available = items.len() > limit;
    items.truncate(limit);
    CoreCodeList {
        term: term.clone(),
        campuses: campuses_of(&targets),
        items,
        more_available,
        truncated: None,
    }
}

list_data!(CoreCodeList, items);

// ---------------------------------------------------------------------------
// filters options
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OptionList {
    field: FilterOptionsFieldV2,
    items: Vec<FilterOptionV2>,
    /// The instance has more values than the limit let it return.
    more_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<SizeTruncation>,
}

pub(crate) fn filter_options(response: &FilterOptionsResponseV2) -> OptionList {
    OptionList {
        field: response.field,
        items: response.options.clone(),
        more_available: response.truncated,
        truncated: None,
    }
}

list_data!(OptionList, items);

// ---------------------------------------------------------------------------
// courses search
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CourseList {
    page: PageInfoV1,
    items: Vec<CourseItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<SizeTruncation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CourseItem {
    course: String,
    code: String,
    title: Option<String>,
    credits: Option<String>,
    /// How many variants the course has; title and credits are those of
    /// the first.
    variants: usize,
    sections: SectionCounts,
    sample: Vec<SectionSample>,
    #[serde(rename = "match")]
    matched: MatchSummary,
    unknown_fields: UnknownFields,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SectionCounts {
    total: usize,
    by_state: StateCounts,
}

#[derive(Clone, Debug, Default, Serialize)]
struct StateCounts {
    #[serde(rename = "OPEN")]
    open: usize,
    #[serde(rename = "CLOSED")]
    closed: usize,
    #[serde(rename = "UNKNOWN")]
    unknown: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SectionSample {
    section: String,
    section_number: Option<String>,
    open: QueryOpen,
    /// The section's own match: whether it met every section filter, or
    /// stays in only because some of its data is not known.
    #[serde(rename = "match")]
    matched: MatchSummary,
    unknown_fields: UnknownFields,
}

/// Credits as the browser page writes them. The course data writes a number
/// of credits as its whole part and its fraction joined by `_`, such as
/// `4_0` or `1_5`; the page writes it in decimal without the fraction's
/// trailing zeros, `4` or `1.5`, and keeps a value of any other form, such
/// as `BA`, as it is. The test, like the page's, ignores white space around
/// the value and takes the digits 0 to 9 only.
fn credits_text(value: String) -> String {
    // The white space JavaScript's trim removes, which the page uses: Rust's
    // white space without U+0085, and U+FEFF.
    let trimmed =
        value.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    match trimmed.split_once('_') {
        Some((whole, fraction)) if digits(whole) && digits(fraction) => {
            match fraction.trim_end_matches('0') {
                "" => whole.to_owned(),
                fraction => format!("{whole}.{fraction}"),
            }
        }
        _ => value,
    }
}

/// The credits of `variant` as the page writes them; see [`credits_text`].
fn credits(variant: &NormalizedCourseVariantV1, unknown: &mut UnknownFields) -> Option<String> {
    unknown.known("credits", &variant.credits).map(credits_text)
}

/// The title and credits of `variant`, or both unknown without one.
fn title_and_credits(
    variant: Option<&NormalizedCourseVariantV1>,
    unknown: &mut UnknownFields,
) -> (Option<String>, Option<String>) {
    match variant {
        Some(variant) => (
            unknown.known("title", &variant.title),
            credits(variant, unknown),
        ),
        None => {
            unknown.mark("title");
            unknown.mark("credits");
            (None, None)
        }
    }
}

pub(crate) fn courses(
    response: &CourseQueryResponseV1,
    sample_size: usize,
    at: OffsetDateTime,
) -> CourseList {
    let items = response
        .items
        .iter()
        .map(|item| {
            let mut unknown = UnknownFields::default();
            let (title, credits) = title_and_credits(
                item.variants.first().map(|variant| &variant.variant),
                &mut unknown,
            );
            let sections: Vec<&SectionQueryItemV1> = item
                .variants
                .iter()
                .flat_map(|variant| variant.sections.iter())
                .collect();
            let mut by_state = StateCounts::default();
            for section in &sections {
                match section.open.state {
                    LiveOpenStateV1::Open => by_state.open += 1,
                    LiveOpenStateV1::Closed => by_state.closed += 1,
                    LiveOpenStateV1::Unknown => by_state.unknown += 1,
                }
            }
            CourseItem {
                course: course_text(&item.group.key),
                code: item.group.key.course_string().as_str().to_owned(),
                title,
                credits,
                variants: item.variants.len(),
                sections: SectionCounts {
                    total: sections.len(),
                    by_state,
                },
                sample: sections
                    .iter()
                    .take(sample_size)
                    .map(|section| {
                        let mut unknown = UnknownFields::default();
                        SectionSample {
                            section: section.section.key.to_string(),
                            section_number: unknown
                                .known("sectionNumber", &section.section.section_number),
                            open: query_open(&section.open, at, &mut unknown),
                            matched: match_summary(&section.explanation),
                            unknown_fields: unknown,
                        }
                    })
                    .collect(),
                matched: match_summary(&item.explanation),
                unknown_fields: unknown,
            }
        })
        .collect();
    CourseList {
        page: response.page,
        items,
        truncated: None,
    }
}

list_data!(CourseList, items);

// ---------------------------------------------------------------------------
// sections search, sections show and the sections of courses show
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SectionList {
    page: PageInfoV1,
    items: Vec<SectionItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<SizeTruncation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SectionItem {
    section: String,
    course: String,
    title: Option<String>,
    section_number: Option<String>,
    credits: Option<String>,
    instructors: Option<Vec<String>>,
    modality: CatalogModality,
    synchronicity: CatalogSynchronicity,
    meetings: Option<Vec<Meeting>>,
    open: QueryOpen,
    #[serde(rename = "match")]
    matched: MatchSummary,
    unknown_fields: UnknownFields,
}

pub(crate) fn sections(response: &SectionQueryResponseV1, at: OffsetDateTime) -> SectionList {
    let items = response
        .items
        .iter()
        .map(|item| {
            let mut unknown = UnknownFields::default();
            let section = &item.section.section;
            let (title, credits) = title_and_credits(Some(&item.variant), &mut unknown);
            SectionItem {
                section: section.key.to_string(),
                course: course_text(item.variant.key.group()),
                title,
                section_number: unknown.known("sectionNumber", &section.section_number),
                credits,
                instructors: unknown.known("instructors", &section.instructors),
                modality: section.delivery_modality,
                synchronicity: section.synchronicity,
                meetings: meetings(section, &item.section.occurrences, &mut unknown),
                open: query_open(&item.section.open, at, &mut unknown),
                matched: match_summary(&item.section.explanation),
                unknown_fields: unknown,
            }
        })
        .collect();
    SectionList {
        page: response.page,
        items,
        truncated: None,
    }
}

list_data!(SectionList, items);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CourseDetail {
    course: String,
    code: String,
    variants: Vec<VariantDetail>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VariantDetail {
    title: Option<String>,
    credits: Option<String>,
    level: Option<String>,
    prerequisite: CatalogPrerequisiteState,
    core_codes: Option<Vec<String>>,
    sections: Vec<CourseSection>,
    unknown_fields: UnknownFields,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CourseSection {
    section: String,
    section_number: Option<String>,
    instructors: Option<Vec<String>>,
    modality: CatalogModality,
    synchronicity: CatalogSynchronicity,
    meetings: Option<Vec<Meeting>>,
    open: QueryOpen,
    unknown_fields: UnknownFields,
}

pub(crate) fn course_detail(response: &CourseDetailResponseV1, at: OffsetDateTime) -> CourseDetail {
    let course = &response.course;
    CourseDetail {
        course: course_text(&course.group.key),
        code: course.group.key.course_string().as_str().to_owned(),
        variants: course
            .variants
            .iter()
            .map(|item| {
                let variant = &item.variant;
                let mut unknown = UnknownFields::default();
                VariantDetail {
                    title: unknown.known("title", &variant.title),
                    credits: credits(variant, &mut unknown),
                    level: unknown.known("level", &variant.level),
                    prerequisite: variant.prerequisite_state,
                    core_codes: unknown.known("coreCodes", &variant.core_codes),
                    sections: item
                        .sections
                        .iter()
                        .map(|section_item| {
                            let section = &section_item.section;
                            let mut unknown = UnknownFields::default();
                            CourseSection {
                                section: section.key.to_string(),
                                section_number: unknown
                                    .known("sectionNumber", &section.section_number),
                                instructors: unknown.known("instructors", &section.instructors),
                                modality: section.delivery_modality,
                                synchronicity: section.synchronicity,
                                meetings: meetings(
                                    section,
                                    &section_item.occurrences,
                                    &mut unknown,
                                ),
                                open: query_open(&section_item.open, at, &mut unknown),
                                unknown_fields: unknown,
                            }
                        })
                        .collect(),
                    unknown_fields: unknown,
                }
            })
            .collect(),
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SectionDetail {
    section: String,
    course: String,
    title: Option<String>,
    section_number: Option<String>,
    subtitle: Option<String>,
    credits: Option<String>,
    instructors: Option<Vec<String>>,
    modality: CatalogModality,
    synchronicity: CatalogSynchronicity,
    meetings: Option<Vec<Meeting>>,
    exam_code: Option<String>,
    session_dates: Option<String>,
    notes: Option<String>,
    comments: Option<String>,
    permission: Permission,
    open: QueryOpen,
    unknown_fields: UnknownFields,
}

/// The special permission a section needs to be added or dropped; a null
/// code that is not named in unknownFields means none is needed.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Permission {
    add_code: Option<String>,
    add_description: Option<String>,
    drop_code: Option<String>,
    drop_description: Option<String>,
}

pub(crate) fn section_detail(
    response: &SectionDetailResponseV1,
    at: OffsetDateTime,
) -> SectionDetail {
    let section = &response.section.section;
    let variant = &response.variant;
    let mut unknown = UnknownFields::default();
    let (title, credits) = title_and_credits(Some(variant), &mut unknown);
    SectionDetail {
        section: section.key.to_string(),
        course: course_text(variant.key.group()),
        title,
        section_number: unknown.known("sectionNumber", &section.section_number),
        subtitle: unknown.known("subtitle", &section.subtitle),
        credits,
        instructors: unknown.known("instructors", &section.instructors),
        modality: section.delivery_modality,
        synchronicity: section.synchronicity,
        meetings: meetings(section, &response.section.occurrences, &mut unknown),
        exam_code: unknown.known("examCode", &section.exam_code),
        session_dates: unknown.known("sessionDates", &section.session_dates),
        notes: unknown.known("notes", &section.section_notes),
        comments: unknown.known("comments", &section.comments_text),
        permission: Permission {
            add_code: unknown.known("permission.addCode", &section.special_permission_add_code),
            add_description: unknown.known(
                "permission.addDescription",
                &section.special_permission_add_description,
            ),
            drop_code: unknown.known("permission.dropCode", &section.special_permission_drop_code),
            drop_description: unknown.known(
                "permission.dropDescription",
                &section.special_permission_drop_description,
            ),
        },
        open: query_open(&response.section.open, at, &mut unknown),
        unknown_fields: unknown,
    }
}

// ---------------------------------------------------------------------------
// open status
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenStatusSummary {
    sections: Vec<OpenSectionItem>,
    /// The keys asked about that the course data does not contain.
    not_found: Vec<String>,
    targets: Vec<OpenTargetSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<SizeTruncation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenSectionItem {
    section: String,
    open: StatusOpen,
    last_observation_id: Option<TraceId>,
    unknown_fields: UnknownFields,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenTargetSummary {
    target: String,
    freshness: OpenFreshnessV1,
    /// Null when no failure is recorded, which is known.
    #[serde(with = "time::serde::rfc3339::option")]
    latest_failure_at: Option<OffsetDateTime>,
    unknown_fields: UnknownFields,
}

impl OpenStatusSummary {
    pub(crate) fn found_none(&self) -> bool {
        self.sections.is_empty()
    }

    pub(crate) fn not_found(&self) -> &[String] {
        &self.not_found
    }
}

/// The open status of `requested`, in that order, from the answers of the
/// open-seat record; a key no answer carries is not found.
pub(crate) fn open_status(
    requested: &[SectionKey],
    answers: &[OpenBatchStatusV1],
    at: OffsetDateTime,
) -> OpenStatusSummary {
    let mut sections = Vec::new();
    let mut not_found = Vec::new();
    for key in requested {
        let status = answers
            .iter()
            .flat_map(|answer| answer.sections.iter())
            .find(|status| &status.section_key == key);
        match status {
            Some(status) => {
                let mut unknown = UnknownFields::default();
                let open = status_open(status, at, &mut unknown);
                sections.push(OpenSectionItem {
                    section: key.to_string(),
                    open,
                    last_observation_id: unknown
                        .present("lastObservationId", status.last_observation_id),
                    unknown_fields: unknown,
                });
            }
            None => not_found.push(key.to_string()),
        }
    }
    let mut targets: Vec<OpenTargetSummary> = Vec::new();
    for answer in answers {
        let refresh = &answer.refresh;
        let target = target_text(&refresh.batch.target());
        let freshness = &refresh.freshness;
        let mut unknown = UnknownFields::default();
        unknown.present("freshness.observedAt", freshness.observed_at);
        unknown.present("freshness.freshUntil", freshness.fresh_until);
        unknown.present(
            "freshness.lastKnownGoodAgeSeconds",
            freshness.last_known_good_age_seconds,
        );
        targets.retain(|seen| seen.target != target);
        targets.push(OpenTargetSummary {
            target,
            freshness: freshness.clone(),
            latest_failure_at: refresh
                .latest_failure
                .as_ref()
                .map(|failure| failure.failed_at),
            unknown_fields: unknown,
        });
    }
    OpenStatusSummary {
        sections,
        not_found,
        targets,
        truncated: None,
    }
}

list_data!(OpenStatusSummary, sections);

// ---------------------------------------------------------------------------
// The full view of a search
// ---------------------------------------------------------------------------

/// A search answer whose items `--max-bytes` may shorten.
pub(crate) trait ItemList: Clone + Serialize {
    fn item_count(&self) -> usize;
    fn keep_items(&mut self, keep: usize);
}

impl ItemList for CourseQueryResponseV1 {
    fn item_count(&self) -> usize {
        self.items.len()
    }

    fn keep_items(&mut self, keep: usize) {
        self.items.truncate(keep);
    }
}

impl ItemList for SectionQueryResponseV1 {
    fn item_count(&self) -> usize {
        self.items.len()
    }

    fn keep_items(&mut self, keep: usize) {
        self.items.truncate(keep);
    }
}

/// The instance's `data` as it sent it. Its fields are written in place, so
/// unless `--max-bytes` shortened it, it is the same JSON the instance
/// wrote; when shortened, `truncated` is added after them.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Full<T: ItemList> {
    #[serde(flatten)]
    data: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<SizeTruncation>,
}

impl<T: ItemList> Full<T> {
    pub(crate) const fn new(data: T) -> Self {
        Self {
            data,
            truncated: None,
        }
    }
}

impl<T: ItemList> ListData for Full<T> {
    fn len(&self) -> usize {
        self.data.item_count()
    }

    fn first(&self, keep: usize) -> Self {
        let mut data = self.data.clone();
        data.keep_items(keep);
        Self {
            data,
            truncated: Some(SizeTruncation::new(keep, self.data.item_count())),
        }
    }
}

#[cfg(test)]
mod tests;
