//! The summary view against goldens of answers built with the contract's
//! own types, and the four properties every view keeps: names outside ASCII
//! escaped, whole items dropped for `--max-bytes`, the full view written
//! byte for byte as the instance wrote it, and every open status whole.

use std::io::Cursor;

use bcsp_contracts::{
    ApiErrorBody, ApiErrorCode, ApiErrorDetail, ApiErrorEnvelope, CATALOG_CONTRACT_VERSION,
    CatalogContentVersion, CatalogCoreCodeDictionaryV1, CatalogCoreCodeOptionV1,
    CatalogDiagnosticCode, CatalogDiscoveryAvailability, CatalogDiscoveryPointV1,
    CatalogDiscoveryProvenanceV1, CatalogDiscoverySourceId, CatalogDiscoverySourceKind,
    CatalogDiscoveryStatusV1, CatalogInstructorReliability, CatalogOccurrenceEvidence,
    CatalogOccurrenceKeyV1, CatalogOpenStatusProvenance, CatalogPayloadDigest, CatalogProvenanceV1,
    CatalogRequiredness, CatalogSnapshotOpenStatusV1, CatalogSourceKind, CatalogSubjectCode,
    CatalogSubjectProvenanceV1, CatalogSubjectV1, CatalogTargetV1, CatalogUnknownReason,
    CourseQueryItemV1, CourseVariantKey, CourseVariantQueryItemV1, HttpSuccessEnvelope,
    MatchReason, NormalizedCourseGroupV1, OPEN_CONTRACT_VERSION, OpenBatchKey, OpenCircuitState,
    OpenCircuitStatusV1, OpenCounterSnapshotV1, OpenFailureClass, OpenFailurePointV1,
    OpenPullCountsV1, OpenRefreshStatusV1, OpenSchedulerLane, OpenSchedulerStatusV1, OpenSequence,
    QUERY_CONTRACT_VERSION, ReasonField, RutgersDay, RutgersDayTimezone, SectionSearchItemV1,
    ServiceAutomaticTermSummaryV2, ServiceIssueV1, ServiceRuntimeV1, ServiceTargetErrorV2,
    ServiceTargetStatusV2, ServiceTermWindowV2, ServiceVisibleTermV2,
};
use serde::de::DeserializeOwned;
use time::Duration as Span;
use time::macros::datetime;

use super::*;
use crate::cli::golden;
use crate::cli::http::{self, MAX_RESPONSE_BODY_BYTES};
use crate::cli::output::{self, ExitStatus, Payload, Response, Style};

fn at() -> OffsetDateTime {
    datetime!(2026-11-20 15:00:00 UTC)
}

fn trace(value: u64) -> TraceId {
    format!("00000000-0000-4000-8000-{value:012x}")
        .parse()
        .unwrap()
}

fn absent<T>() -> CatalogFieldKnowledge<T> {
    CatalogFieldKnowledge::absent()
}

fn present<T>(value: T) -> CatalogFieldKnowledge<T> {
    CatalogFieldKnowledge::present(value)
}

fn not_known<T>() -> CatalogFieldKnowledge<T> {
    CatalogFieldKnowledge::unknown(CatalogUnknownReason::SourceUnavailable)
}

fn text(value: &str) -> CatalogFieldKnowledge<String> {
    present(value.to_owned())
}

/// An instructor whose name is not ASCII.
const NAME: &str = "Zo\u{eb} \u{d1}\u{fa}\u{f1}ez";

fn group(course: &str) -> CourseGroupKey {
    CourseGroupKey::try_new("92026", "NB", course).unwrap()
}

fn variant_key(course: &str, seed: char) -> CourseVariantKey {
    CourseVariantKey::try_new(
        group(course),
        &format!("v1:{}", seed.to_string().repeat(64)),
    )
    .unwrap()
}

fn section_key(index: &str) -> SectionKey {
    SectionKey::try_new("92026", "NB", index).unwrap()
}

fn variant(
    course: &str,
    seed: char,
    title: CatalogFieldKnowledge<String>,
    sections: &[&str],
) -> NormalizedCourseVariantV1 {
    NormalizedCourseVariantV1 {
        key: variant_key(course, seed),
        title,
        expanded_title: absent(),
        description: absent(),
        notes: absent(),
        subject_group_notes: absent(),
        subject_notes: absent(),
        unit_notes: absent(),
        synopsis_url: absent(),
        prerequisite_notes: absent(),
        prerequisite_state: CatalogPrerequisiteState::Has,
        // As the course data writes 4 credits.
        credits: text("4_0"),
        level: text("U"),
        subject_code: text("198"),
        subject_description: text("Computer Science"),
        course_number: text("111"),
        supplement_code: absent(),
        school_code: text("01"),
        offering_unit: absent(),
        offering_unit_title: absent(),
        core_codes: present(vec!["QQ".to_owned(), "QR".to_owned()]),
        campus_locations: absent(),
        section_keys: sections.iter().map(|index| section_key(index)).collect(),
    }
}

fn section(course: &str, seed: char, index: &str) -> NormalizedSectionV1 {
    let key = section_key(index);
    NormalizedSectionV1 {
        key: key.clone(),
        variant_key: variant_key(course, seed),
        section_number: text("01"),
        subtitle: absent(),
        subtopic: absent(),
        section_notes: absent(),
        session_dates: absent(),
        session_date_print_indicator: absent(),
        comments: absent(),
        comments_text: absent(),
        cross_listed_sections_text: absent(),
        cross_listed_section_type: absent(),
        instructors: present(vec![NAME.to_owned(), "Pat Smith".to_owned()]),
        instructor_reliability: CatalogInstructorReliability::NameOnly,
        raw_section_course_type: absent(),
        delivery_modality: CatalogModality::OnCampusOrInPerson,
        synchronicity: CatalogSynchronicity::Sync,
        exam_code: text("A"),
        exam_code_text: absent(),
        special_permission_add_code: absent(),
        special_permission_add_description: absent(),
        special_permission_drop_code: absent(),
        special_permission_drop_description: absent(),
        major_codes: absent(),
        unit_codes: absent(),
        minor_codes: absent(),
        honor_program_codes: absent(),
        unit_majors: absent(),
        eligibility_text: absent(),
        open_to_text: absent(),
        catalog_open_status: CatalogSnapshotOpenStatusV1 {
            value: present(true),
            provenance: CatalogOpenStatusProvenance::CatalogSnapshotOnly,
        },
        occurrence_keys: present(vec![CatalogOccurrenceKeyV1 {
            section: key,
            ordinal: 0,
        }]),
    }
}

fn occurrence(index: &str) -> NormalizedOccurrenceV1 {
    NormalizedOccurrenceV1 {
        key: CatalogOccurrenceKeyV1 {
            section: section_key(index),
            ordinal: 0,
        },
        raw_code: absent(),
        raw_description: absent(),
        modality: present(CatalogModality::OnCampusOrInPerson),
        synchronicity: present(CatalogSynchronicity::Sync),
        raw_day: absent(),
        days: present(vec!["M".to_owned(), "TH".to_owned()]),
        raw_start_time: absent(),
        raw_end_time: absent(),
        time: CatalogTimeKnowledgeV1::Known {
            start_minute: 600,
            end_minute: 680,
        },
        start_date: absent(),
        end_date: absent(),
        campus: text("CAC"),
        campus_name: text("College Avenue"),
        building: text("HH"),
        room: text("A1"),
        requiredness: CatalogRequiredness::UnknownRequiredness,
        kind: CatalogOccurrenceKind::Scheduled,
        evidence: CatalogOccurrenceEvidence::Physical,
        normalization_reason: CatalogDiagnosticCode::try_from("MEETING").unwrap(),
    }
}

/// A meeting whose times are to be announced, on days not known.
fn tba(index: &str) -> NormalizedOccurrenceV1 {
    NormalizedOccurrenceV1 {
        days: not_known(),
        time: CatalogTimeKnowledgeV1::Empty,
        building: absent(),
        room: absent(),
        ..occurrence(index)
    }
}

fn fresh_open() -> LiveOpenEvidenceV1 {
    LiveOpenEvidenceV1 {
        state: LiveOpenStateV1::Open,
        observed_at: Some(at() - Span::seconds(30)),
        fresh_until: Some(at() + Span::seconds(30)),
        uncertainty: None,
    }
}

fn stale_closed() -> LiveOpenEvidenceV1 {
    LiveOpenEvidenceV1 {
        state: LiveOpenStateV1::Closed,
        observed_at: Some(at() - Span::minutes(10)),
        fresh_until: Some(at() - Span::minutes(9)),
        uncertainty: Some(MatchReasonCode::SourceUnavailable),
    }
}

fn unknown_open() -> LiveOpenEvidenceV1 {
    LiveOpenEvidenceV1 {
        state: LiveOpenStateV1::Unknown,
        observed_at: None,
        fresh_until: None,
        uncertainty: Some(MatchReasonCode::MissingReliableData),
    }
}

fn uncertain(reasons: &[(&str, MatchReasonCode)]) -> MatchExplanation {
    MatchExplanation::try_new(
        MatchOutcome::Uncertain,
        reasons
            .iter()
            .map(|(field, code)| MatchReason::new(*code, ReasonField::try_from(*field).unwrap()))
            .collect(),
    )
    .unwrap()
}

fn item(
    section: NormalizedSectionV1,
    occurrences: Vec<NormalizedOccurrenceV1>,
    open: LiveOpenEvidenceV1,
    explanation: MatchExplanation,
) -> SectionQueryItemV1 {
    SectionQueryItemV1 {
        section,
        occurrences,
        open,
        explanation,
        filter_matches: Vec::new(),
    }
}

/// Three sections: open and fresh, with a known meeting; closed and stale,
/// with a TBA meeting and a section number not known, kept only as
/// UNCERTAIN; and one whose open status, meetings and instructors are not
/// known.
fn three_sections() -> Vec<SectionQueryItemV1> {
    let mut second = section("01:198:111", 'a', "09224");
    second.section_number = not_known();
    let mut third = section("01:198:111", 'a', "09225");
    third.occurrence_keys = not_known();
    third.instructors = not_known();
    vec![
        item(
            section("01:198:111", 'a', "09223"),
            vec![occurrence("09223")],
            fresh_open(),
            MatchExplanation::matched(),
        ),
        item(
            second,
            vec![tba("09224")],
            stale_closed(),
            uncertain(&[("FLT-S06", MatchReasonCode::Tba)]),
        ),
        item(
            third,
            Vec::new(),
            unknown_open(),
            MatchExplanation::matched(),
        ),
    ]
}

fn section_response(items: Vec<SectionQueryItemV1>) -> SectionQueryResponseV1 {
    let variant = variant(
        "01:198:111",
        'a',
        text("Intro to Computer Science"),
        &["09223", "09224", "09225"],
    );
    let total = u64::try_from(items.len()).unwrap();
    SectionQueryResponseV1 {
        contract_version: QUERY_CONTRACT_VERSION,
        page: PageInfoV1 {
            page: 1,
            page_size: 20,
            total,
            total_pages: u32::from(total > 0),
        },
        items: items
            .into_iter()
            .map(|section| SectionSearchItemV1 {
                variant: variant.clone(),
                section,
                course_filter_matches: Vec::new(),
                text_match: None,
            })
            .collect(),
    }
}

fn course_response() -> CourseQueryResponseV1 {
    let first = variant(
        "01:198:111",
        'a',
        text("Intro to Computer Science"),
        &["09223", "09224", "09225"],
    );
    let mut second = variant("01:198:112", 'b', not_known(), &["09330"]);
    second.credits = not_known();
    let mut lone = section("01:198:112", 'b', "09330");
    lone.section_number = not_known();
    CourseQueryResponseV1 {
        contract_version: QUERY_CONTRACT_VERSION,
        page: PageInfoV1 {
            page: 1,
            page_size: 10,
            total: 2,
            total_pages: 1,
        },
        items: vec![
            CourseQueryItemV1 {
                group: NormalizedCourseGroupV1 {
                    key: group("01:198:111"),
                    variant_keys: vec![first.key.clone()],
                },
                explanation: MatchExplanation::matched(),
                variants: vec![CourseVariantQueryItemV1 {
                    variant: first,
                    explanation: MatchExplanation::matched(),
                    filter_matches: Vec::new(),
                    text_match: None,
                    sections: three_sections(),
                }],
            },
            CourseQueryItemV1 {
                group: NormalizedCourseGroupV1 {
                    key: group("01:198:112"),
                    variant_keys: vec![second.key.clone()],
                },
                explanation: uncertain(&[
                    ("FLT-C07", MatchReasonCode::MissingReliableData),
                    ("FLT-S06", MatchReasonCode::Tba),
                ]),
                variants: vec![CourseVariantQueryItemV1 {
                    variant: second,
                    explanation: uncertain(&[("FLT-C07", MatchReasonCode::MissingReliableData)]),
                    filter_matches: Vec::new(),
                    text_match: None,
                    sections: vec![item(
                        lone,
                        vec![tba("09330")],
                        unknown_open(),
                        uncertain(&[("FLT-S06", MatchReasonCode::Tba)]),
                    )],
                }],
            },
        ],
    }
}

fn course_detail_response() -> CourseDetailResponseV1 {
    let first = variant(
        "01:198:111",
        'a',
        text("Intro to Computer Science"),
        &["09223", "09224"],
    );
    let mut second = variant("01:198:111", 'b', text("Topics: Data"), &["09226"]);
    second.credits = text("1_5");
    second.level = not_known();
    second.core_codes = not_known();
    second.prerequisite_state = CatalogPrerequisiteState::Unknown;
    let mut sections = three_sections();
    let topics = sections.pop().map(|mut third| {
        third.section.key = section_key("09226");
        third.section.variant_key = second.key.clone();
        third
    });
    CourseDetailResponseV1 {
        contract_version: QUERY_CONTRACT_VERSION,
        course: CourseQueryItemV1 {
            group: NormalizedCourseGroupV1 {
                key: group("01:198:111"),
                variant_keys: vec![first.key.clone(), second.key.clone()],
            },
            explanation: MatchExplanation::matched(),
            variants: vec![
                CourseVariantQueryItemV1 {
                    variant: first,
                    explanation: MatchExplanation::matched(),
                    filter_matches: Vec::new(),
                    text_match: None,
                    sections,
                },
                CourseVariantQueryItemV1 {
                    variant: second,
                    explanation: MatchExplanation::matched(),
                    filter_matches: Vec::new(),
                    text_match: None,
                    sections: topics.into_iter().collect(),
                },
            ],
        },
    }
}

fn section_detail_response() -> SectionDetailResponseV1 {
    let mut detail = section("01:198:111", 'a', "09224");
    detail.subtitle = not_known();
    detail.section_notes = text("Meets with 01:198:112.");
    detail.comments_text = not_known();
    detail.special_permission_add_code = text("P");
    detail.special_permission_add_description = text("Department permission");
    detail.special_permission_drop_code = CatalogFieldKnowledge::explicit_null();
    detail.special_permission_drop_description = not_known();
    let mut variant = variant(
        "01:198:111",
        'a',
        text("Intro to Computer Science"),
        &["09224"],
    );
    // A value that is not a number of credits.
    variant.credits = text("BA");
    SectionDetailResponseV1 {
        contract_version: QUERY_CONTRACT_VERSION,
        variant,
        section: item(
            detail,
            vec![occurrence("09224")],
            stale_closed(),
            MatchExplanation::matched(),
        ),
    }
}

fn counters() -> OpenCounterSnapshotV1 {
    OpenCounterSnapshotV1 {
        run_counts: None,
        today_counts: OpenPullCountsV1 {
            attempted: 3,
            succeeded: 2,
            failed: 1,
            empty: 0,
        },
        rutgers_day: RutgersDay::try_from("2026-11-20").unwrap(),
        day_timezone: RutgersDayTimezone::AmericaNewYork,
    }
}

fn section_status(
    index: &str,
    state: OpenState,
    freshness: OpenFreshnessV1,
    observation: Option<TraceId>,
) -> OpenSectionStatusV1 {
    OpenSectionStatusV1 {
        contract_version: OPEN_CONTRACT_VERSION,
        section_key: section_key(index),
        state,
        last_observation_id: observation,
        catalog_content_version: Some(CatalogContentVersion::try_from(3).unwrap()),
        freshness,
        scheduler_lag_milliseconds: 40,
        counter_snapshot: counters(),
    }
}

/// The answer for 09223 (open, fresh), 09224 (closed, stale) and 09225
/// (never observed); 09999 is left out, as the instance leaves out a key the
/// course data does not contain.
fn batch_status() -> OpenBatchStatusV1 {
    let stale = OpenFreshnessV1 {
        state: OpenFreshnessState::Stale,
        observed_at: Some(at() - Span::minutes(10)),
        fresh_until: Some(at() - Span::minutes(9)),
        last_known_good_age_seconds: Some(600),
        uncertainty: Some(OpenUncertaintyReason::StaleLastKnownGood),
    };
    OpenBatchStatusV1::new(
        OpenRefreshStatusV1 {
            contract_version: OPEN_CONTRACT_VERSION,
            batch: OpenBatchKey::try_new("92026", "NB").unwrap(),
            catalog_content_version: Some(CatalogContentVersion::try_from(3).unwrap()),
            latest_attempt: None,
            latest_failure: Some(OpenFailurePointV1 {
                attempt_sequence: OpenSequence::try_from(6).unwrap(),
                failed_at: at() - Span::minutes(5),
                failure_class: OpenFailureClass::Http5xx,
            }),
            last_valid_observation: None,
            last_body_change_at: None,
            last_state_change_at: None,
            freshness: stale.clone(),
            scheduler: OpenSchedulerStatusV1 {
                lane: OpenSchedulerLane::General,
                requested_general_interval_seconds: 30,
                requested_effective_interval_seconds: 30,
                active_watch_count: 0,
                next_due_at: None,
                in_flight: false,
                scheduler_lag_milliseconds: 0,
                actual_start_to_start_interval_milliseconds: None,
                failure_streak: 1,
            },
            circuit: OpenCircuitStatusV1 {
                state: OpenCircuitState::Closed,
                reason: None,
                opened_at: None,
                retry_at: None,
                diagnostic_recheck_required: false,
            },
            counter_snapshot: counters(),
        },
        vec![
            section_status(
                "09223",
                OpenState::Open,
                OpenFreshnessV1 {
                    state: OpenFreshnessState::Fresh,
                    observed_at: Some(at() - Span::seconds(30)),
                    fresh_until: Some(at() + Span::seconds(30)),
                    last_known_good_age_seconds: Some(30),
                    uncertainty: None,
                },
                Some(trace(0x91)),
            ),
            section_status("09224", OpenState::Closed, stale, Some(trace(0x92))),
            section_status(
                "09225",
                OpenState::Unknown,
                OpenFreshnessV1 {
                    state: OpenFreshnessState::Unknown,
                    observed_at: None,
                    fresh_until: None,
                    last_known_good_age_seconds: None,
                    uncertainty: Some(OpenUncertaintyReason::NeverObserved),
                },
                None,
            ),
        ],
    )
}

fn requested_keys() -> Vec<SectionKey> {
    ["09223", "09224", "09999", "09225"]
        .into_iter()
        .map(section_key)
        .collect()
}

fn service_status() -> ServiceStatusV2 {
    let term = |text: &str| TermId::try_from(text).unwrap();
    let visible = |text: &str, offset: i8, publication, auto: bool| ServiceVisibleTermV2 {
        term: term(text),
        relative_offset: offset,
        publication,
        auto_managed: auto,
        manual_pull_allowed: !auto,
        watchable: auto,
    };
    let target = |term: &str| TermCampusKey::try_new(term, "NB").unwrap();
    ServiceStatusV2 {
        contract_version: 2,
        observed_at: at(),
        runtime: ServiceRuntimeV1::Local,
        level: ServiceLevelV1::PartiallyReady,
        discovery: CatalogDiscoveryStatusV1 {
            availability: CatalogDiscoveryAvailability::Current,
            latest_attempt: None,
            last_success: Some(CatalogDiscoveryPointV1 {
                observation_id: trace(0x50),
                observed_at: at() - Span::hours(1),
                content_version: Some(CatalogContentVersion::try_from(2).unwrap()),
            }),
            is_stale: false,
            error: None,
        },
        term_window: ServiceTermWindowV2 {
            current_term: term("92026"),
            next_term: term("02027"),
            visible_terms: vec![
                visible("12026", -2, ServiceTermPublicationV2::Published, false),
                visible("72026", -1, ServiceTermPublicationV2::Published, false),
                visible("92026", 0, ServiceTermPublicationV2::Published, true),
                visible("02027", 1, ServiceTermPublicationV2::Unknown, true),
                // A term ID that is not a season code and a year has no label
                // to give.
                visible("T2026F", 2, ServiceTermPublicationV2::Unpublished, true),
            ],
        },
        automatic_term_summaries: ["92026", "02027", "T2026F"]
            .into_iter()
            .map(|id| ServiceAutomaticTermSummaryV2 {
                term: term(id),
                ready_target_count: u64::from(id == "92026"),
                total_target_count: 3,
            })
            .collect(),
        operations: Vec::new(),
        targets: vec![
            ServiceTargetStatusV2 {
                target: target("92026"),
                primary: true,
                snapshot_availability: ServiceSnapshotAvailabilityV2::Ready,
                work_state: ServiceWorkStateV2::Idle,
                stage: None,
                usable: true,
                catalog_content_version: Some(CatalogContentVersion::try_from(3).unwrap()),
                last_complete_at: Some(at() - Span::minutes(2)),
                next_retry_at: None,
                error: None,
            },
            ServiceTargetStatusV2 {
                target: target("02027"),
                primary: false,
                snapshot_availability: ServiceSnapshotAvailabilityV2::NoCompleteSnapshot,
                work_state: ServiceWorkStateV2::RetryWait,
                stage: Some(ServiceOperationStageV2::CatalogFetch),
                usable: false,
                catalog_content_version: None,
                last_complete_at: None,
                next_retry_at: Some(at() + Span::minutes(1)),
                error: Some(ServiceTargetErrorV2 {
                    code: "CATALOG_HTTP_STATUS".to_owned(),
                    http_status: Some(503),
                    content_type: None,
                    content_encoding: None,
                    decoded_bytes: None,
                    error_class: None,
                    error_chain: None,
                    trace_id: Some(trace(0x77)),
                }),
            },
        ],
        issues: vec![ServiceIssueV1 {
            component: ServiceIssueComponentV1::Catalog,
            target: Some(target("02027")),
            code: "CATALOG_FETCH_FAILED".to_owned(),
            severity: ServiceIssueSeverityV1::Degraded,
            recovery: ServiceIssueRecoveryV1::AutomaticRetry,
            retry_at: Some(at() + Span::minutes(1)),
        }],
    }
}

fn discovery() -> CatalogDiscoveryResponseV1 {
    let digest = CatalogPayloadDigest::try_from("c".repeat(64)).unwrap();
    let provenance = CatalogDiscoveryProvenanceV1 {
        observation_id: trace(0x51),
        source_id: CatalogDiscoverySourceId::try_from("SELECTOR").unwrap(),
        source_kind: CatalogDiscoverySourceKind::Selector,
        observed_at: at() - Span::hours(1),
        payload_digest: digest.clone(),
    };
    let target = |term: &str, campus: &str| TermCampusKey::try_new(term, campus).unwrap();
    let subject = |term: &str, campus: &str, code: &str, label: CatalogFieldKnowledge<String>| {
        CatalogSubjectV1 {
            target: target(term, campus),
            code: CatalogSubjectCode::try_from(code).unwrap(),
            label,
            provenance: CatalogSubjectProvenanceV1::Discovery {
                discovery: provenance.clone(),
            },
        }
    };
    let dictionary =
        |campus: &str, options: Vec<CatalogCoreCodeOptionV1>| CatalogCoreCodeDictionaryV1 {
            target: target("92026", campus),
            content_version: CatalogContentVersion::try_from(3).unwrap(),
            provenance: CatalogProvenanceV1 {
                observation_id: trace(0x52),
                source: CatalogSourceKind::RutgersCatalog,
                target: target("92026", campus),
                observed_at: at() - Span::hours(1),
                payload_digest: digest.clone(),
            },
            options,
        };
    let core = |code: &str, description: CatalogFieldKnowledge<String>| CatalogCoreCodeOptionV1 {
        code: code.to_owned(),
        description,
    };
    CatalogDiscoveryResponseV1 {
        contract_version: CATALOG_CONTRACT_VERSION,
        observed_at: at(),
        status: CatalogDiscoveryStatusV1 {
            availability: CatalogDiscoveryAvailability::Current,
            latest_attempt: None,
            last_success: None,
            is_stale: false,
            error: None,
        },
        sources: Vec::new(),
        targets: [("92026", "NB"), ("92026", "NK"), ("02027", "NB")]
            .into_iter()
            .map(|(term, campus)| CatalogTargetV1 {
                key: target(term, campus),
                term_label: text(term),
                campus_label: text(campus),
                provenance: provenance.clone(),
            })
            .collect(),
        subjects: vec![
            subject("92026", "NB", "198", text("Computer Science")),
            subject("92026", "NB", "640", text("Mathematics")),
            subject("92026", "NK", "198", text("Computer Science")),
            subject("92026", "NB", "999", not_known()),
            subject("02027", "NB", "198", text("Computer Science")),
        ],
        core_code_dictionaries: vec![
            dictionary(
                "NB",
                vec![
                    core("QQ", text("Quantitative and formal reasoning")),
                    core("WC", text("Writing and communication")),
                    core("AH", not_known()),
                ],
            ),
            dictionary(
                "NK",
                vec![
                    core("QQ", text("Quantitative and formal reasoning")),
                    core("WC", text("Writing")),
                ],
            ),
        ],
    }
}

fn option_response() -> FilterOptionsResponseV2 {
    FilterOptionsResponseV2 {
        contract_version: QUERY_CONTRACT_VERSION,
        field: FilterOptionsFieldV2::Instructor,
        target_versions: Vec::new(),
        options: ["Pat Smith", NAME]
            .into_iter()
            .map(|name| FilterOptionV2 {
                value: name.to_owned(),
                label: name.to_owned(),
            })
            .collect(),
        truncated: true,
    }
}

fn json(value: &impl Serialize) -> serde_json::Value {
    serde_json::to_value(value).unwrap()
}

/// Several cases of one projection in one golden, in this order.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Cases<A: Serialize, B: Serialize, C: Serialize> {
    first: A,
    second: B,
    third: C,
}

#[test]
fn every_summary_matches_its_golden() {
    let term = TermId::try_from("92026").unwrap();
    let empty_courses = CourseQueryResponseV1 {
        contract_version: QUERY_CONTRACT_VERSION,
        page: PageInfoV1 {
            page: 1,
            page_size: 10,
            total: 0,
            total_pages: 0,
        },
        items: Vec::new(),
    };
    // The targets the instance accepted for the term: every campus it offers,
    // or the one asked for.
    let every = [
        TermCampusKey::try_new("92026", "NB").unwrap(),
        TermCampusKey::try_new("92026", "NK").unwrap(),
    ];
    let nk = [TermCampusKey::try_new("92026", "NK").unwrap()];
    // Written from the typed values, so the files show the fields in the
    // order a caller reads them.
    for (name, text) in [
        (
            "projection-service-status.json",
            golden::pretty(&service(&service_status())),
        ),
        (
            // Every campus of the term; a query on one campus; a limit that
            // leaves matches out.
            "projection-catalog-subjects.json",
            golden::pretty(&Cases {
                first: subjects(&discovery(), &term, &every, None, 10),
                second: subjects(&discovery(), &term, &nk, Some("COMP"), 10),
                third: subjects(&discovery(), &term, &every, None, 2),
            }),
        ),
        (
            // Every campus of the term; a query; a limit.
            "projection-catalog-core-codes.json",
            golden::pretty(&Cases {
                first: core_codes(&discovery(), &term, &every, None, 10),
                second: core_codes(&discovery(), &term, &every, Some("writ"), 10),
                third: core_codes(&discovery(), &term, &nk, None, 1),
            }),
        ),
        (
            "projection-filter-options.json",
            golden::pretty(&filter_options(&option_response())),
        ),
        (
            "projection-courses-search.json",
            golden::pretty(&courses(&course_response(), 2, at())),
        ),
        (
            "projection-courses-search-empty.json",
            golden::pretty(&courses(&empty_courses, 5, at())),
        ),
        (
            "projection-courses-show.json",
            golden::pretty(&course_detail(&course_detail_response(), at())),
        ),
        (
            "projection-sections-search.json",
            golden::pretty(&sections(&section_response(three_sections()), at())),
        ),
        (
            "projection-sections-search-empty.json",
            golden::pretty(&sections(&section_response(Vec::new()), at())),
        ),
        (
            "projection-sections-show.json",
            golden::pretty(&section_detail(&section_detail_response(), at())),
        ),
        (
            "projection-open-status.json",
            golden::pretty(&open_status(&requested_keys(), &[batch_status()], at())),
        ),
    ] {
        golden::assert_matches(name, &text);
    }
}

#[test]
fn a_catalog_list_covers_the_accepted_targets_whose_dictionaries_the_answer_holds() {
    let term = TermId::try_from("92026").unwrap();
    // Only the targets the instance accepted are listed: NB alone leaves the
    // subjects of NK out.
    let nb = [TermCampusKey::try_new("92026", "NB").unwrap()];
    let listed = json(&subjects(&discovery(), &term, &nb, None, 10));
    assert_eq!(listed["campuses"], serde_json::json!(["NB"]));
    let items = listed["items"].as_array().unwrap();
    assert!(!items.is_empty());
    assert!(items.iter().all(|item| item["campus"] == "NB"), "{listed}");
    // A target whose dictionaries the answer does not hold -- 02027/NB has a
    // subject in the fixture but no core code dictionary -- is not covered:
    // its campus is left out, and its subjects with it.
    let next = TermId::try_from("02027").unwrap();
    let uncovered = [TermCampusKey::try_new("02027", "NB").unwrap()];
    for list in [
        json(&subjects(&discovery(), &next, &uncovered, None, 10)),
        json(&core_codes(&discovery(), &next, &uncovered, None, 10)),
    ] {
        assert_eq!(list["campuses"], serde_json::json!([]), "{list}");
        assert_eq!(list["items"], serde_json::json!([]), "{list}");
    }
    // Nothing accepted, nothing listed, whatever the answer holds.
    let none = json(&core_codes(&discovery(), &term, &[], None, 10));
    assert_eq!(none["campuses"], serde_json::json!([]));
    assert_eq!(none["items"], serde_json::json!([]));
}

#[test]
fn a_field_not_known_is_null_and_named_and_one_left_empty_is_only_null() {
    let summary = json(&section_detail(&section_detail_response(), at()));
    let unknown: Vec<&str> = summary["unknownFields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    for name in ["subtitle", "comments", "permission.dropDescription"] {
        assert!(unknown.contains(&name), "{name}: {unknown:?}");
    }
    assert!(summary["subtitle"].is_null());
    assert!(summary["permission"]["dropDescription"].is_null());
    // Stated empty by the source: null, and known.
    assert!(summary["sessionDates"].is_null());
    assert!(summary["permission"]["dropCode"].is_null());
    for name in [
        "sessionDates",
        "permission.dropCode",
        "title",
        "open.observedAt",
    ] {
        assert!(!unknown.contains(&name), "{name}: {unknown:?}");
    }
    // Meetings the instance does not know are null, not an empty list.
    let sections = json(&sections(&section_response(three_sections()), at()));
    let third = &sections["items"][2];
    assert!(third["meetings"].is_null());
    assert!(third["instructors"].is_null());
    let names = third["unknownFields"].as_array().unwrap();
    for name in [
        "meetings",
        "instructors",
        "open.observedAt",
        "open.freshUntil",
    ] {
        assert!(
            names.contains(&serde_json::json!(name)),
            "{name}: {names:?}"
        );
    }
    // A TBA meeting has no times, and says so.
    let second = &sections["items"][1];
    assert!(second["meetings"][0]["start"].is_null());
    assert_eq!(
        second["meetings"][0]["unknownFields"],
        serde_json::json!(["days", "start", "end"])
    );
    // A term and campus whose open seats were never observed names the
    // times of its freshness; no failure recorded is null and known.
    let mut never = batch_status();
    never.refresh.freshness = OpenFreshnessV1 {
        state: OpenFreshnessState::Unknown,
        observed_at: None,
        fresh_until: None,
        last_known_good_age_seconds: None,
        uncertainty: Some(OpenUncertaintyReason::NeverObserved),
    };
    never.refresh.latest_failure = None;
    let status = json(&open_status(&requested_keys(), &[never], at()));
    let target = &status["targets"][0];
    assert!(target["freshness"]["observedAt"].is_null());
    assert!(target["latestFailureAt"].is_null());
    assert_eq!(
        target["unknownFields"],
        serde_json::json!([
            "freshness.observedAt",
            "freshness.freshUntil",
            "freshness.lastKnownGoodAgeSeconds"
        ])
    );
    let observed = json(&open_status(&requested_keys(), &[batch_status()], at()));
    assert_eq!(
        observed["targets"][0]["unknownFields"],
        serde_json::json!([])
    );
}

#[test]
fn credits_are_written_as_the_browser_page_writes_them() {
    for (data, written) in [
        ("4_0", "4"),
        ("1_5", "1.5"),
        ("0_5", "0.5"),
        ("12_0", "12"),
        ("BA", "BA"),
        ("", ""),
        ("4_50", "4.5"),
        ("3_25", "3.25"),
        ("4_00", "4"),
        ("04_0", "04"),
        (" 3_0\t", "3"),
        ("\u{feff}2_0", "2"),
        (" BA ", " BA "),
        ("4", "4"),
        ("4.5", "4.5"),
        ("4_", "4_"),
        ("_5", "_5"),
        ("1_5_0", "1_5_0"),
        ("1-3", "1-3"),
        ("\u{85}4_0", "\u{85}4_0"),
        ("\u{ff14}_\u{ff10}", "\u{ff14}_\u{ff10}"),
    ] {
        assert_eq!(credits_text(data.to_owned()), written, "{data:?}");
    }

    // Each of the four summaries with credits writes them so; a value not
    // known stays null and named, and the full view keeps the course data's
    // form.
    let mut search = course_response();
    search.items[0].variants[0].variant.credits = text("1_5");
    let summary = json(&courses(&search, 1, at()));
    assert_eq!(summary["items"][0]["credits"], "1.5");
    assert!(summary["items"][1]["credits"].is_null());
    assert!(
        summary["items"][1]["unknownFields"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("credits"))
    );
    let full = json(&Full::new(search));
    assert_eq!(
        full["items"][0]["variants"][0]["variant"]["credits"]["presence"]["value"],
        "1_5"
    );

    let mut found = section_response(three_sections());
    found.items[0].variant.credits = text("12_0");
    found.items[1].variant.credits = text("BA");
    found.items[2].variant.credits = not_known();
    let summary = json(&sections(&found, at()));
    assert_eq!(summary["items"][0]["credits"], "12");
    assert_eq!(summary["items"][1]["credits"], "BA");
    assert!(summary["items"][2]["credits"].is_null());
    assert!(
        summary["items"][2]["unknownFields"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("credits"))
    );
    let full = json(&Full::new(found));
    assert_eq!(
        full["items"][0]["variant"]["credits"]["presence"]["value"],
        "12_0"
    );

    let detail = json(&course_detail(&course_detail_response(), at()));
    assert_eq!(detail["variants"][0]["credits"], "4");
    assert_eq!(detail["variants"][1]["credits"], "1.5");
    let full = json(&course_detail_response());
    assert_eq!(
        full["course"]["variants"][0]["variant"]["credits"]["presence"]["value"],
        "4_0"
    );
    assert_eq!(
        full["course"]["variants"][1]["variant"]["credits"]["presence"]["value"],
        "1_5"
    );

    let mut one = section_detail_response();
    one.variant.credits = text("0_5");
    assert_eq!(json(&section_detail(&one, at()))["credits"], "0.5");
    assert_eq!(
        json(&section_detail(&section_detail_response(), at()))["credits"],
        "BA"
    );
}

/// Every object with a `source` of QUERY or OPEN_STATUS -- an open status --
/// carries state, observedAt, freshUntil, uncertainty and freshAtEvaluation,
/// and no object carries a bare open flag.
fn assert_every_open_status_is_whole(value: &serde_json::Value, path: &str, found: &mut usize) {
    match value {
        serde_json::Value::Object(map) => {
            if map
                .get("source")
                .is_some_and(|source| source == "QUERY" || source == "OPEN_STATUS")
            {
                *found += 1;
                for key in [
                    "state",
                    "observedAt",
                    "freshUntil",
                    "uncertainty",
                    "freshAtEvaluation",
                ] {
                    assert!(map.contains_key(key), "{path}: no {key} in {value}");
                }
                assert!(map["state"].is_string(), "{path}");
                assert!(map["freshAtEvaluation"].is_boolean(), "{path}");
                if map["source"] == "OPEN_STATUS" {
                    for key in ["freshness", "lastKnownGoodAgeSeconds", "ageSeconds"] {
                        assert!(map.contains_key(key), "{path}: no {key} in {value}");
                    }
                }
            }
            for (key, child) in map {
                assert!(
                    !(key == "open" && child.is_boolean()),
                    "{path}: a bare open flag"
                );
                assert_every_open_status_is_whole(child, &format!("{path}.{key}"), found);
            }
        }
        serde_json::Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                assert_every_open_status_is_whole(child, &format!("{path}[{index}]"), found);
            }
        }
        _ => {}
    }
}

#[test]
fn every_open_status_keeps_its_times_uncertainty_and_source() {
    let mut found = 0;
    for value in [
        json(&courses(&course_response(), 5, at())),
        json(&sections(&section_response(three_sections()), at())),
        json(&course_detail(&course_detail_response(), at())),
        json(&section_detail(&section_detail_response(), at())),
        json(&open_status(&requested_keys(), &[batch_status()], at())),
    ] {
        assert_every_open_status_is_whole(&value, "data", &mut found);
    }
    // The samples of both courses, the sections of the search, of both
    // variants of the detail, the one section, and the open statuses.
    assert_eq!(found, 4 + 3 + 3 + 1 + 3);

    // Fresh only while freshUntil is later than the evaluation.
    let summary = json(&sections(&section_response(three_sections()), at()));
    let freshness: Vec<bool> = summary["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["open"]["freshAtEvaluation"].as_bool().unwrap())
        .collect();
    assert_eq!(freshness, [true, false, false]);
    let exactly_at = LiveOpenEvidenceV1 {
        fresh_until: Some(at()),
        ..fresh_open()
    };
    let mut unknown = UnknownFields::default();
    assert!(!query_open(&exactly_at, at(), &mut unknown).fresh_at_evaluation);
    assert!(unknown.names().is_empty());
    let status = json(&open_status(&requested_keys(), &[batch_status()], at()));
    assert_eq!(status["sections"][0]["open"]["ageSeconds"], 30);
    assert_eq!(status["sections"][1]["open"]["ageSeconds"], 600);
    assert!(status["sections"][2]["open"]["ageSeconds"].is_null());
    assert_eq!(status["notFound"], serde_json::json!(["92026/NB/09999"]));
}

fn document(response: Response, style: Style, max_bytes: Option<u64>) -> (Vec<u8>, ExitStatus) {
    let written = output::finish(response, Some("test"), style, max_bytes);
    (written.bytes, written.exit)
}

fn success(payload: Payload) -> Response {
    let mut response = Response::success(payload);
    response.evaluated_at = Some(at());
    response.view = Some("summary");
    response
}

#[test]
fn names_outside_ascii_are_escaped_unless_utf8_is_asked_for() {
    let summary = || Payload::list(sections(&section_response(three_sections()), at()));
    let (escaped, exit) = document(success(summary()), Style::default(), None);
    assert_eq!(exit, ExitStatus::Success);
    assert!(escaped.is_ascii());
    let text = String::from_utf8(escaped.clone()).unwrap();
    // U+00EB, U+00D1, U+00FA and U+00F1, each as its escape.
    let backslash = '\\';
    let expected = format!("Zo{backslash}u00eb {backslash}u00d1{backslash}u00fa{backslash}u00f1ez");
    assert!(text.contains(&expected), "{text}");
    let (raw, _) = document(
        success(summary()),
        Style {
            pretty: false,
            utf8: true,
        },
        None,
    );
    assert!(String::from_utf8(raw.clone()).unwrap().contains(NAME));
    let read =
        |bytes: &[u8]| serde_json::from_slice::<serde_json::Value>(bytes).unwrap()["data"].clone();
    assert_eq!(
        read(&escaped),
        read(&raw),
        "the escapes mean the same names"
    );
}

#[test]
fn max_bytes_drops_whole_items_from_the_end_and_says_so() {
    let many: Vec<SectionQueryItemV1> = (0..60)
        .map(|index| {
            let mut entry = three_sections().remove(0);
            entry.section.key = section_key(&format!("{:05}", 10_000 + index));
            entry
        })
        .collect();
    let response = section_response(many);
    let limit = 8_192_u64;
    for (name, payload) in [
        ("summary", Payload::list(sections(&response, at()))),
        ("full", Payload::list(Full::new(response.clone()))),
    ] {
        let (bytes, exit) = document(success(payload), Style::default(), Some(limit));
        assert_eq!(exit, ExitStatus::Success, "{name}");
        assert!(bytes.len() as u64 <= limit, "{name}: {}", bytes.len());
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let items = value["data"]["items"].as_array().unwrap();
        let returned = items.len();
        assert!(returned > 0 && returned < 60, "{name}: {returned}");
        for (index, entry) in items.iter().enumerate() {
            let key = if name == "summary" {
                entry["section"].as_str().unwrap().to_owned()
            } else {
                let key = &entry["section"]["section"]["key"];
                format!(
                    "{}/{}/{}",
                    key["term"].as_str().unwrap(),
                    key["campus"].as_str().unwrap(),
                    key["index"].as_str().unwrap()
                )
            };
            assert_eq!(key, format!("92026/NB/{:05}", 10_000 + index), "{name}");
        }
        assert_eq!(
            value["data"]["truncated"],
            serde_json::json!({ "returned": returned, "omitted": 60 - returned, "reason": "MAX_BYTES" }),
            "{name}"
        );
        // The page stays as the instance gave it.
        assert_eq!(value["data"]["page"]["total"], 60, "{name}");
        if name == "summary" {
            let one_more = sections(&response, at()).first(returned + 1);
            let (bytes, _) = document(success(Payload::plain(one_more)), Style::default(), None);
            assert!(bytes.len() as u64 > limit, "the most that fits");
        }
    }
    // Without a list to shorten, a result that does not fit is refused.
    let (bytes, exit) = document(
        success(Payload::plain(section_detail(
            &section_detail_response(),
            at(),
        ))),
        Style::default(),
        Some(1_024),
    );
    assert_eq!(exit, ExitStatus::Rejected);
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["error"]["code"], "OUTPUT_TOO_LARGE");
}

/// The bytes of `data` in one written document.
fn data_bytes(document: &[u8]) -> &[u8] {
    let text = std::str::from_utf8(document).unwrap();
    let start = text.find(r#""data":"#).expect("data") + r#""data":"#.len();
    let end = text.rfind(r#","meta":{"release""#).expect("meta");
    &document[start..end]
}

/// What an instance sends for `value`, as the shared product routes write a
/// success: the envelope, serialized by serde_json. Returns the answer and
/// the bytes of its `data`.
fn answered(value: &impl Serialize) -> (http::Response, Vec<u8>) {
    let body = serde_json::to_vec(&HttpSuccessEnvelope::new(value)).unwrap();
    let prefix = br#"{"protocolVersion":1,"data":"#;
    assert!(body.starts_with(prefix) && body.ends_with(b"}"));
    let data = body[prefix.len()..body.len() - 1].to_vec();
    let mut raw = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    raw.extend_from_slice(&body);
    let response = http::read_response(Cursor::new(raw), MAX_RESPONSE_BODY_BYTES).unwrap();
    (response, data)
}

fn full_round_trip<T: DeserializeOwned + Serialize>(value: &T, payload: impl Fn(T) -> Payload) {
    let (response, sent) = answered(value);
    let decoded: T = http::success_data("/test", &response).unwrap();
    let (written, exit) = document(
        success(payload(decoded)),
        Style {
            pretty: false,
            utf8: true,
        },
        None,
    );
    assert_eq!(exit, ExitStatus::Success);
    assert_eq!(
        String::from_utf8_lossy(data_bytes(&written)),
        String::from_utf8_lossy(&sent),
        "the full view writes the instance's data byte for byte"
    );
}

#[test]
fn the_full_view_is_the_instances_data_byte_for_byte() {
    full_round_trip(&course_response(), |value| Payload::list(Full::new(value)));
    full_round_trip(&section_response(three_sections()), |value| {
        Payload::list(Full::new(value))
    });
    full_round_trip(&course_detail_response(), Payload::plain);
    full_round_trip(&section_detail_response(), Payload::plain);
    full_round_trip(&service_status(), Payload::plain);
    full_round_trip(&option_response(), Payload::plain);
    full_round_trip(&vec![batch_status(), batch_status()], Payload::plain);
    full_round_trip(&discovery(), Payload::plain);
}

/// An error answer as the shared product routes write one.
fn error_answer(status: u16, code: ApiErrorCode, details: Vec<ApiErrorDetail>) -> http::Response {
    let body = serde_json::to_vec(&ApiErrorEnvelope::new(
        ApiErrorBody::new(code, trace(0xe1)).with_details(details),
    ))
    .unwrap();
    let mut raw = format!(
        "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    raw.extend_from_slice(&body);
    http::read_response(Cursor::new(raw), MAX_RESPONSE_BODY_BYTES).unwrap()
}

#[test]
fn error_answers_become_documents_that_match_their_goldens() {
    let not_ready = http::server_error(
        "/api/v1/query/courses",
        &error_answer(
            503,
            ApiErrorCode::SearchDataNotReady,
            vec![ApiErrorDetail::TargetNotReady {
                target: TermCampusKey::try_new("02027", "NB").unwrap(),
            }],
        ),
    )
    // What the client adds once --wait-ready has passed.
    .with_retry_after(2);
    assert_eq!(not_ready.exit(), ExitStatus::Unavailable);
    let not_found = http::server_error(
        "/api/v1/query/section-detail",
        &error_answer(404, ApiErrorCode::SectionNotFound, Vec::new()),
    );
    assert_eq!(not_found.exit(), ExitStatus::NotFound);
    for (name, command, error) in [
        (
            "error-503-search-data-not-ready.json",
            "courses search",
            not_ready,
        ),
        (
            "error-404-section-not-found.json",
            "sections show",
            not_found,
        ),
    ] {
        let mut response = Response::failure(error);
        response.evaluated_at = Some(at());
        response.view = Some("summary");
        let written = output::finish(
            response,
            Some(command),
            Style {
                pretty: true,
                utf8: false,
            },
            None,
        );
        golden::assert_matches(name, &String::from_utf8(written.bytes).unwrap());
    }
}
