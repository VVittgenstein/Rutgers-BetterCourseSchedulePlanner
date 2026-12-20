//! Resident catalogs are charged once per `Arc`, outside the query index. The
//! outer struct includes all inline fields. A vector owns its allocation plus
//! the allocations of its initialized elements, never their inline size twice.
use super::*;
use bcsp_catalog::CatalogRowFacts;
use bcsp_contracts::{
    CatalogCommentV1, CatalogFieldKnowledge, CatalogFieldPresence, CatalogOccurrenceKeyV1,
    CatalogProvenanceV1, CatalogUnitMajorV1, CourseGroupKey, CourseVariantKey,
    NormalizedCourseGroupV1, NormalizedCourseVariantV1, NormalizedOccurrenceV1,
    NormalizedSectionV1, SectionKey,
};
use serde_json::Value;

pub(super) fn compact(mut catalog: NormalizedCatalogV1) -> (Arc<NormalizedCatalogV1>, u64) {
    let bytes = (size_of::<NormalizedCatalogV1>() as u64).saturating_add(catalog.compact_heap());
    (Arc::new(catalog), bytes)
}

trait Compact {
    fn compact_heap(&mut self) -> u64;
}

impl Compact for String {
    fn compact_heap(&mut self) -> u64 {
        self.shrink_to_fit();
        self.capacity() as u64
    }
}

impl<T: Compact> Compact for Vec<T> {
    fn compact_heap(&mut self) -> u64 {
        self.shrink_to_fit();
        let buffer = (self.capacity() as u64).saturating_mul(size_of::<T>() as u64);
        self.iter_mut()
            .fold(buffer, |sum, item| sum.saturating_add(item.compact_heap()))
    }
}

impl<T: Compact> Compact for CatalogFieldKnowledge<T> {
    fn compact_heap(&mut self) -> u64 {
        match self {
            Self::Known {
                presence: CatalogFieldPresence::Present { value },
            } => value.compact_heap(),
            _ => 0,
        }
    }
}

// The projector constructs opaque validated strings by cloning keys or
// copying &str. Each resulting String has capacity equal to its UTF-8 length.
// Re-publication clones these same keys and parses another fixed-width digest.
trait KeyBytes {
    fn key_bytes(&self) -> usize;
}
impl KeyBytes for TermCampusKey {
    fn key_bytes(&self) -> usize {
        self.term().as_str().len() + self.campus().as_str().len()
    }
}
impl KeyBytes for CourseGroupKey {
    fn key_bytes(&self) -> usize {
        self.term().as_str().len()
            + self.campus().as_str().len()
            + self.course_string().as_str().len()
    }
}
impl KeyBytes for CourseVariantKey {
    fn key_bytes(&self) -> usize {
        self.group().key_bytes() + self.fingerprint().as_str().len()
    }
}
impl KeyBytes for SectionKey {
    fn key_bytes(&self) -> usize {
        self.term().as_str().len() + self.campus().as_str().len() + self.index().as_str().len()
    }
}

pub(super) fn provenance_bytes(p: &CatalogProvenanceV1) -> u64 {
    (p.target.key_bytes() + p.payload_digest.as_str().len()) as u64
}

impl Compact for CatalogProvenanceV1 {
    fn compact_heap(&mut self) -> u64 {
        provenance_bytes(self)
    }
}

impl Compact for bcsp_contracts::CatalogDiagnosticCode {
    fn compact_heap(&mut self) -> u64 {
        self.as_str().len() as u64
    }
}

// Destructure exhaustively so adding a contract field requires a sizing decision.
macro_rules! compact_fields {
    ($name:ident { $($field:ident),* ; $($inline:ident),* }) => {
        impl Compact for $name {
            fn compact_heap(&mut self) -> u64 {
                let Self { $($field,)* $($inline: _,)* } = self;
                let mut sum = 0u64;
                $(sum = sum.saturating_add($field.compact_heap());)*
                sum
            }
        }
    };
}

impl Compact for TermCampusKey {
    fn compact_heap(&mut self) -> u64 {
        self.key_bytes() as u64
    }
}
impl Compact for CourseGroupKey {
    fn compact_heap(&mut self) -> u64 {
        self.key_bytes() as u64
    }
}
impl Compact for CourseVariantKey {
    fn compact_heap(&mut self) -> u64 {
        self.key_bytes() as u64
    }
}
impl Compact for SectionKey {
    fn compact_heap(&mut self) -> u64 {
        self.key_bytes() as u64
    }
}

compact_fields!(NormalizedCatalogV1 {
    target, provenance, course_groups, course_variants, sections, occurrences;
    contract_version, content_version
});
compact_fields!(NormalizedCourseGroupV1 { key, variant_keys; });
compact_fields!(NormalizedCourseVariantV1 {
    key, title, expanded_title, description, notes, subject_group_notes, subject_notes,
    unit_notes, synopsis_url, prerequisite_notes, credits, level, subject_code,
    subject_description, course_number, supplement_code, school_code, offering_unit,
    offering_unit_title, core_codes, campus_locations, section_keys;
    prerequisite_state
});
compact_fields!(NormalizedSectionV1 {
    key, variant_key, section_number, subtitle, subtopic, section_notes, session_dates,
    session_date_print_indicator, comments, comments_text, cross_listed_sections_text,
    cross_listed_section_type, instructors, raw_section_course_type, exam_code, exam_code_text,
    special_permission_add_code, special_permission_add_description, special_permission_drop_code,
    special_permission_drop_description, major_codes, unit_codes, minor_codes, honor_program_codes,
    unit_majors, eligibility_text, open_to_text, occurrence_keys;
    instructor_reliability, delivery_modality, synchronicity, catalog_open_status
});
compact_fields!(CatalogUnitMajorV1 { unit_code, major_code; });
compact_fields!(CatalogCommentV1 { code, description; });
compact_fields!(CatalogOccurrenceKeyV1 { section; ordinal });
compact_fields!(NormalizedOccurrenceV1 {
    key, raw_code, raw_description, raw_day, days, raw_start_time, raw_end_time,
    start_date, end_date, campus, campus_name, building, room, normalization_reason;
    modality, synchronicity, time, requiredness, kind, evidence
});

/// Single-pass upper bound over the compacted bytes of `NormalizedCatalogV1`
/// that avoids allocating intermediate deduplication sets when far below budget.
pub(super) fn upper<F: CatalogRowFacts>(
    raw: &PublishedCatalogSnapshot<F>,
) -> Result<u64, PreparedServingError> {
    fn value_heap_upper(value: &Value, text_multiplier: u64) -> u64 {
        match value {
            Value::String(s) => (s.len() as u64).saturating_mul(text_multiplier),
            Value::Number(_) => 32,
            Value::Array(items) => items.iter().fold(
                (items.len() as u64).saturating_mul(size_of::<CatalogCommentV1>() as u64 + 16),
                |acc, item| acc.saturating_add(value_heap_upper(item, text_multiplier)),
            ),
            Value::Object(fields) => fields.values().fold(0u64, |acc, v| {
                acc.saturating_add(value_heap_upper(v, text_multiplier))
            }),
            Value::Null | Value::Bool(_) => 0,
        }
    }
    fn facts_heap_upper(value: &Value) -> u64 {
        let Some(fields) = value.as_object() else {
            return value_heap_upper(value, 2);
        };
        fields.iter().fold(0u64, |acc, (name, field)| {
            let multiplier = if name == "comments" { 2 } else { 1 };
            acc.saturating_add(value_heap_upper(field, multiplier))
        })
    }

    let digest_len = raw
        .publication
        .source_content_sha256
        .as_ref()
        .map_or(128, String::len) as u64;
    let mut n = (size_of::<NormalizedCatalogV1>() + 2 * raw.target.key_bytes()) as u64 + digest_len;
    for g in &raw.snapshot.course_groups {
        n = n.saturating_add((size_of::<NormalizedCourseGroupV1>() + g.key.key_bytes()) as u64);
    }
    for v in &raw.snapshot.course_variants {
        let key_heap = v.key.key_bytes();
        n = n.saturating_add(
            (size_of::<NormalizedCourseVariantV1>() + size_of::<CourseVariantKey>() + 2 * key_heap)
                as u64
                + facts_heap_upper(&v.canonical_facts),
        );
    }
    for s in &raw.snapshot.sections {
        let sec_heap = s.key.key_bytes();
        let var_heap = s.variant_key.key_bytes();
        n = n.saturating_add(
            (size_of::<NormalizedSectionV1>() + size_of::<SectionKey>() + 2 * sec_heap + var_heap)
                as u64
                + facts_heap_upper(s.canonical_facts.decode_row()?.as_ref()),
        );
    }
    for o in &raw.snapshot.occurrences {
        let sec_heap = o.section_key.key_bytes();
        let days_upper = o.weekday.as_ref().map_or(0, |w| {
            (w.len() as u64 + 1).saturating_mul(size_of::<String>() as u64 + 1)
        });
        n = n.saturating_add(
            (size_of::<NormalizedOccurrenceV1>()
                + size_of::<CatalogOccurrenceKeyV1>()
                + 2 * sec_heap
                + o.normalization_reason.len()) as u64
                + days_upper
                + facts_heap_upper(o.canonical_facts.decode_row()?.as_ref()),
        );
    }
    Ok(n)
}

// Predict the compacted projection from borrowed canonical facts. Charge the
// fixed arrays and all scalar strings first, before deduplicating structured
// fields. The projector still validates ownership, hashes and derived values.
const VARIANT_TEXT: &[&str] = &[
    "title",
    "expandedTitle",
    "courseDescription",
    "courseNotes",
    "subjectGroupNotes",
    "subjectNotes",
    "unitNotes",
    "synopsisUrl",
    "preReqNotes",
    "level",
    "subject",
    "subjectDescription",
    "courseNumber",
    "supplementCode",
    "offeringUnitCode",
    "offeringUnitTitle",
];
const SECTION_TEXT: &[&str] = &[
    "number",
    "subtitle",
    "subtopic",
    "sectionNotes",
    "sessionDates",
    "sessionDatePrintIndicator",
    "crossListedSectionType",
    "sectionCourseType",
    "examCode",
    "examCodeText",
    "specialPermissionAddCode",
    "specialPermissionAddCodeDescription",
    "specialPermissionDropCode",
    "specialPermissionDropCodeDescription",
    "sectionEligibility",
    "openToText",
];
const MEETING_TEXT: &[&str] = &[
    "meetingModeCode",
    "meetingModeDesc",
    "meetingDay",
    "startTimeMilitary",
    "endTimeMilitary",
    "campusLocation",
    "campusName",
    "buildingCode",
    "roomNumber",
];

fn scalar_bytes(f: &Value, names: &[&str], trim: bool) -> usize {
    names
        .iter()
        .filter_map(|k| f.get(k)?.as_str())
        .map(|v| if trim { v.trim().len() } else { v.len() })
        .sum()
}

fn string_slot(s: &str) -> usize {
    size_of::<String>() + s.len()
}

fn unique<'a, T: Ord>(
    array: Option<&'a Value>,
    item: impl Fn(&'a Value) -> Option<T>,
) -> Option<BTreeSet<T>> {
    array?.as_array()?.iter().map(item).collect()
}

fn code(v: &Value) -> Option<&str> {
    v.as_str()
        .or_else(|| v.get("code")?.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn variant_fields(f: &Value) -> usize {
    let object = |field: &str| {
        f.get(field)
            .filter(|v| v.is_object() && v.get("$malformed").is_none())
    };
    let school = object("school")
        .and_then(|v| v.get("code")?.as_str())
        .map_or(0, str::len);
    let credits = match object("creditsObject").and_then(|v| v.get("code")) {
        Some(v) => v.as_str().map_or(0, str::len),
        None if f.get("creditsObject").is_none() || object("creditsObject").is_some() => f
            .get("credits")
            .and_then(Value::as_number)
            .map_or(0, |n| n.to_string().len()),
        None => 0,
    };
    let campus = unique(f.get("campusLocations"), |v| v.get("code")?.as_str());
    let core = unique(f.get("coreCodes"), |v| {
        [
            v.as_str(),
            v.get("coreCode").and_then(Value::as_str),
            v.get("code").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
    });
    school
        + credits
        + [campus, core]
            .into_iter()
            .flatten()
            .flatten()
            .map(string_slot)
            .sum::<usize>()
}

fn joined<'a>(rows: impl Iterator<Item = &'a str>) -> usize {
    rows.enumerate()
        .map(|(i, s)| s.len() + if i > 0 { 2 } else { 0 })
        .sum()
}

fn use_structured(derived: Option<&Value>, empty: bool) -> bool {
    derived.is_none()
        || derived
            .and_then(Value::as_str)
            .is_some_and(|s| !empty || s.trim().is_empty())
}

#[derive(Ord, PartialOrd, Eq, PartialEq, Copy, Clone)]
enum CommentText<'a> {
    Absent,
    Null,
    Malformed,
    Text(&'a str),
}

impl<'a> CommentText<'a> {
    fn read(v: Option<&'a Value>) -> Self {
        match v {
            None => Self::Absent,
            Some(Value::Null) => Self::Null,
            Some(Value::String(s)) => Self::Text(s.trim()),
            Some(_) => Self::Malformed,
        }
    }
    fn nonempty(self) -> Option<&'a str> {
        match self {
            Self::Text(s) if !s.is_empty() => Some(s),
            _ => None,
        }
    }
}

fn comments(f: &Value) -> usize {
    let rows = unique(f.get("comments"), |v| {
        let (code, description) = if let Some(s) = v.as_str() {
            (CommentText::Absent, CommentText::Text(s.trim()))
        } else {
            let obj = v.as_object()?;
            (
                CommentText::read(obj.get("code")),
                CommentText::read(obj.get("description")),
            )
        };
        (code.nonempty().is_some() || description.nonempty().is_some())
            .then_some((code, description))
    });
    let items = rows
        .iter()
        .flatten()
        .map(|(c, d)| {
            size_of::<CatalogCommentV1>()
                + c.nonempty().map_or(0, str::len)
                + d.nonempty().map_or(0, str::len)
        })
        .sum::<usize>();
    let text = match rows {
        Some(rows) if use_structured(f.get("commentsText"), rows.is_empty()) => joined(
            rows.into_iter()
                .filter_map(|(c, d)| d.nonempty().or(c.nonempty())),
        ),
        _ => scalar_bytes(f, &["commentsText"], true),
    };
    items + text
}

fn section_fields(f: &Value) -> usize {
    let instructors = f
        .get("instructors")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter().try_fold(0, |sum, row| {
                let name = row.get("name")?.as_str()?.trim();
                (!name.is_empty()).then(|| sum + string_slot(name))
            })
        })
        .unwrap_or(0);
    let listings = match unique(f.get("crossListedSections"), code) {
        Some(codes) if use_structured(f.get("crossListedSectionsText"), codes.is_empty()) => {
            joined(codes.into_iter())
        }
        _ => scalar_bytes(f, &["crossListedSectionsText"], true),
    };
    let mut n = instructors + listings + comments(f);
    for field in ["minors", "honorPrograms"] {
        n += unique(f.get(field), code)
            .into_iter()
            .flatten()
            .map(string_slot)
            .sum::<usize>();
    }
    if let Some(majors) = unique(f.get("majors"), |v| {
        let major = v.get("isMajorCode")?.as_bool()?;
        let unit = v.get("isUnitCode")?.as_bool()?;
        let code = v.get("code")?.as_str()?.trim();
        (major != unit && !code.is_empty()).then_some((major, code))
    }) {
        n += majors
            .into_iter()
            .map(|(_, s)| string_slot(s))
            .sum::<usize>();
    }
    if let Some(pairs) = unique(f.get("unitMajors"), |v| {
        let unit = v.get("unitCode")?.as_str()?.trim();
        let major = v.get("majorCode")?.as_str()?.trim();
        (!unit.is_empty()).then_some((unit, major))
    }) {
        n += pairs
            .into_iter()
            .map(|(u, m)| size_of::<CatalogUnitMajorV1>() + u.len() + m.len())
            .sum::<usize>();
    }
    n
}

pub(super) fn reserve<F: CatalogRowFacts>(
    raw: &PublishedCatalogSnapshot<F>,
    cancellation: Option<&PreparedRebuildCancellation>,
    check: &impl Fn(u64) -> Result<(), PreparedServingError>,
) -> Result<u64, PreparedServingError> {
    let rows = &raw.snapshot;
    if rows.counts() != raw.publication.counts {
        return Err(StorageError::InconsistentPublishedVersion {
            entity_kind: "Catalog counts",
        }
        .into());
    }
    // One parent-list slot per child. All successful projections require
    // each child to have exactly one owner, regardless of source row order.
    let mut bytes = (size_of::<NormalizedCatalogV1>()
        + 2 * raw.target.key_bytes()
        + raw
            .publication
            .source_content_sha256
            .as_ref()
            .map_or(0, String::len)
        + rows.course_groups.len() * size_of::<NormalizedCourseGroupV1>()
        + rows.course_variants.len()
            * (size_of::<NormalizedCourseVariantV1>() + size_of::<CourseVariantKey>())
        + rows.sections.len() * (size_of::<NormalizedSectionV1>() + size_of::<SectionKey>())
        + rows.occurrences.len()
            * (size_of::<NormalizedOccurrenceV1>() + size_of::<CatalogOccurrenceKeyV1>()))
        as u64;
    check(bytes)?;
    let mut charge = |n: usize| {
        check_prepared_rebuild_cancellation(cancellation)?;
        bytes = bytes.saturating_add(n as u64);
        check(bytes)
    };
    for g in &rows.course_groups {
        charge(g.key.key_bytes())?;
    }
    for v in &rows.course_variants {
        charge(2 * v.key.key_bytes() + scalar_bytes(&v.canonical_facts, VARIANT_TEXT, false))?;
    }
    for s in &rows.sections {
        charge(
            2 * s.key.key_bytes()
                + s.variant_key.key_bytes()
                + scalar_bytes(s.canonical_facts.decode_row()?.as_ref(), SECTION_TEXT, true),
        )?;
    }
    for o in &rows.occurrences {
        let days = o
            .weekday
            .as_deref()
            .map_or(0, |s| s.split(',').map(string_slot).sum());
        charge(
            2 * o.section_key.key_bytes()
                + o.normalization_reason.len()
                + days
                + scalar_bytes(
                    o.canonical_facts.decode_row()?.as_ref(),
                    MEETING_TEXT,
                    false,
                ),
        )?;
    }
    #[cfg(test)]
    EXACT_SIZING.with(|targets| targets.borrow_mut().push(raw.target.clone()));
    for v in &rows.course_variants {
        charge(variant_fields(&v.canonical_facts))?;
    }
    for s in &rows.sections {
        charge(section_fields(s.canonical_facts.decode_row()?.as_ref()))?;
    }
    Ok(bytes)
}

pub(super) fn project(
    raw: &PublishedCatalogSnapshot<String>,
    cancellation: Option<&PreparedRebuildCancellation>,
    check: impl Fn(u64) -> Result<(), PreparedServingError>,
) -> Result<(Arc<NormalizedCatalogV1>, u64), PreparedServingError> {
    if check(upper(raw)?).is_err()
        && let Err(error) = reserve(raw, cancellation, &check)
    {
        // Corrupt rows can inflate the estimate. Let the rebuild isolate them
        // before reporting a budget failure that would block every target.
        if matches!(error, PreparedServingError::ResidentBudgetExceeded { .. }) {
            bcsp_catalog::validate_stored_catalog_projection(raw, || {
                check_prepared_rebuild_cancellation(cancellation)
            })?;
        }
        return Err(error);
    }
    #[cfg(test)]
    NORMALIZED_TARGETS.with(|list| list.borrow_mut().push(raw.target.clone()));
    let (catalog, bytes) = compact(to_normalized_catalog_v1(raw)?);
    // The actual capacities remain authoritative if a platform's allocator
    // retains extra space after shrink_to_fit.
    check(bytes)?;
    Ok((catalog, bytes))
}
