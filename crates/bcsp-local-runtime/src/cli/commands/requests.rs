//! The request bodies the query commands build from a command line, checked
//! against the contract's own golden, against bodies the browser page sends,
//! and against goldens under `tests/golden/cli/`.

use std::collections::BTreeSet;
use std::path::Path;

use bcsp_contracts::{
    FILTER_FIELD_COUNT, FilterFieldId, FilterOptionsRequestV2, HttpRequestEnvelope, MAX_PAGE_SIZE,
    PageRequestV1, SectionKey, ServiceTermPublicationV2, ServiceTermWindowV2, ServiceVisibleTermV2,
    TermId,
};

use super::query::{FilterDraft, checking_term, resolve_term};
use super::{catalog, courses, filters, open, sections};
use crate::cli::args::{ParsedArgs, Value, parse, parse_value, resolve};
use crate::cli::golden;
use crate::cli::input::TermArg;
use crate::cli::output::ExitStatus;
use crate::cli::spec::{self, CommandSpec};

fn parsed(words: &[&str]) -> ParsedArgs {
    let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    let (command, rest) =
        resolve(words.clone()).unwrap_or_else(|error| panic!("{words:?}: {error:?}"));
    parse(command, rest).unwrap_or_else(|error| panic!("{words:?}: {error:?}"))
}

fn course_request(words: &[&str]) -> serde_json::Value {
    let args = parsed(words);
    let draft = FilterDraft::from_args(&args).expect("filters");
    let request = courses::search_request(&args, &draft, checking_term(draft.term()))
        .expect("course request");
    serde_json::to_value(request).unwrap()
}

fn envelope(payload: &impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(HttpRequestEnvelope::new(payload)).unwrap()
}

#[test]
fn a_command_line_builds_the_course_request_of_the_contract_golden() {
    // Every filter field, written as a caller would: in mixed case, out of
    // order, with spaces to collapse. The contract normalizes the rest. The
    // golden's term, T2026F, is not a form TERM takes, so the term is given
    // as one and the request built for the golden's, as the command builds
    // it for a term read from the instance's window.
    let args = parsed(&[
        "courses",
        "search",
        "--term",
        "92026",
        "--campus",
        "campus_a",
        "--subject",
        "198",
        "--keyword",
        "structures",
        "--keyword",
        "data",
        "--course-number-band",
        "0",
        "--level",
        "ug",
        "--credits",
        "3..4",
        "--core",
        "cc",
        "--core-mode",
        "ALL",
        "--prerequisite",
        "has",
        "--index",
        "12345",
        "--open-status",
        "OPEN",
        "--modality",
        "online",
        "--sync",
        "sync",
        "--instructor",
        "Ada  Lovelace",
        "--available",
        "mon@9:00-12:00",
        "--location",
        "cac",
        "--exam",
        "a",
        "--permission",
        "required",
        "--page",
        "2",
        "--page-size",
        "50",
    ]);
    let draft = FilterDraft::from_args(&args).expect("filters");
    let request = courses::search_request(&args, &draft, TermId::try_from("T2026F").unwrap())
        .expect("course request");
    let actual = serde_json::to_value(request).unwrap();
    let golden_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../bcsp-contracts/tests/golden/course-query-request-v1.json");
    let expected: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&golden_path).expect("contract golden"))
            .expect("contract golden JSON");
    assert_eq!(actual, expected, "the same fields with the same values");
}

/// Bodies the browser page sent to a running instance, as captured on
/// 2026-11-19; the command line asks the same things the same way.
#[test]
fn the_command_line_sends_what_the_page_sends() {
    let captured = |body: &str| -> serde_json::Value { serde_json::from_str(body).unwrap() };

    let args = parsed(&[
        "courses",
        "search",
        "--term",
        "92026",
        "--campus",
        "NB",
        "--keyword",
        "calculus",
        "--open-status",
        "open",
        "--page-size",
        "25",
    ]);
    let draft = FilterDraft::from_args(&args).unwrap();
    let request = courses::search_request(&args, &draft, checking_term(draft.term())).unwrap();
    assert_eq!(
        envelope(&request),
        captured(
            r#"{"protocolVersion":1,"payload":{"filters":{"contractVersion":3,"values":{"term":"92026","campuses":["NB"],"subjects":[],"keywords":["calculus"],"courseNumberBands":[],"levels":[],"credits":null,"core":{"codes":[],"mode":"ANY"},"prerequisite":"ANY","sectionIndexes":[],"openStatuses":["OPEN"],"modalities":[],"synchronicities":[],"instructors":[],"availability":[],"meetingLocations":{"locations":[],"mode":"ANY_MEETING"},"examCodes":[],"permission":"ANY","includeIncomplete":{"prerequisite":false,"modality":false,"synchronicity":false}}},"page":{"page":1,"pageSize":25},"sort":{"field":"RELEVANCE","direction":"DESCENDING"}}}"#
        )
    );

    let args = parsed(&[
        "filters", "options", "keyword", "--term", "92026", "--campus", "NB", "--query",
        "calculus", "--limit", "50",
    ]);
    let request = filters::options_request(&args, TermId::try_from("92026").unwrap()).unwrap();
    assert_eq!(
        envelope(&request),
        captured(
            r#"{"protocolVersion":1,"payload":{"contractVersion":3,"term":"92026","campuses":["NB"],"field":"KEYWORD","query":"calculus","limit":50}}"#
        )
    );
    // The page leaves out a query it does not have; the command line writes
    // it as null, which the instance reads the same way.
    let args = parsed(&[
        "filters",
        "options",
        "course-level",
        "--term",
        "92026",
        "--campus",
        "NB",
        "--limit",
        "50",
    ]);
    let request = filters::options_request(&args, TermId::try_from("92026").unwrap()).unwrap();
    let page: HttpRequestEnvelope<FilterOptionsRequestV2> = serde_json::from_str(
        r#"{"protocolVersion":1,"payload":{"contractVersion":3,"term":"92026","campuses":["NB"],"field":"COURSE_LEVEL","limit":50}}"#,
    )
    .unwrap();
    assert_eq!(&request, page.payload());

    let requested = vec![
        SectionKey::try_new("92026", "NB", "13274").unwrap(),
        SectionKey::try_new("92026", "NB", "10052").unwrap(),
    ];
    let requests = open::batch_requests(&requested);
    assert_eq!(requests.len(), 1);
    assert_eq!(
        envelope(&requests[0]),
        captured(
            r#"{"protocolVersion":1,"payload":{"contractVersion":1,"batch":{"term":"92026","campus":"NB"},"sectionKeys":[{"term":"92026","campus":"NB","index":"13274"},{"term":"92026","campus":"NB","index":"10052"}]}}"#
        )
    );

    let detail = |words: &[&str]| -> serde_json::Value {
        let args = parsed(words);
        match &args.positional_values()[0] {
            Value::CourseKey(key) => envelope(&bcsp_contracts::CourseDetailRequestV1::new(
                key.key(checking_term(&key.term)),
            )),
            Value::SectionKey(key) => envelope(&bcsp_contracts::SectionDetailRequestV1::new(
                key.key(checking_term(&key.term)),
            )),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        detail(&["courses", "show", "92026/nb/01:640:130"]),
        captured(
            r#"{"protocolVersion":1,"payload":{"contractVersion":3,"key":{"term":"92026","campus":"NB","courseString":"01:640:130"}}}"#
        )
    );
    assert_eq!(
        detail(&["sections", "show", "fall-2026/NB/12830"]),
        captured(
            r#"{"protocolVersion":1,"payload":{"contractVersion":3,"key":{"term":"92026","campus":"NB","index":"12830"}}}"#
        )
    );
}

#[test]
fn the_section_query_request_matches_its_golden() {
    let args = parsed(&[
        "sections",
        "search",
        "--term",
        "92026",
        "--campus",
        "nb",
        "--subject",
        "198",
        "--course-number-band",
        "300",
        "--open-status",
        "open",
        "--open-status",
        "unknown",
        "--modality",
        "ON_CAMPUS_OR_IN_PERSON",
        "--modality",
        "hybrid",
        "--available",
        "TUE@12:00-18:00",
        "--available",
        "thu@12:00-18:00",
        "--include-incomplete",
        "modality,synchronicity",
        "--include-incomplete",
        "modality",
        "--sort",
        "open",
        "--page-size",
        "40",
    ]);
    let draft = FilterDraft::from_args(&args).unwrap();
    let request = sections::search_request(&args, &draft, checking_term(draft.term())).unwrap();
    golden::assert_matches("request-section-query.json", &golden::pretty(&request));
}

#[test]
fn the_filter_options_request_matches_its_golden() {
    let args = parsed(&[
        "filters",
        "options",
        "INSTRUCTOR",
        "--term",
        "92026",
        "--campus",
        "nk",
        "--campus",
        "NB",
        "--query",
        "  smith ",
        "--limit",
        "50",
    ]);
    let request = filters::options_request(&args, checking_term(&args.term("--term"))).unwrap();
    // The contract's validation trims the query and orders the campuses.
    assert_eq!(request.query.as_deref(), Some("smith"));
    golden::assert_matches("request-filter-options.json", &golden::pretty(&request));
}

/// The catalog commands first have the instance check their term and
/// campuses as a search's are checked: a request that names those and
/// nothing else.
#[test]
fn the_catalog_scope_request_matches_its_golden() {
    let args = parsed(&[
        "catalog", "subjects", "--term", "92026", "--campus", "nk", "--campus", "NB", "--campus",
        "nb",
    ]);
    let request = catalog::scope_request(
        checking_term(&args.term("--term")),
        &args.campuses("--campus"),
    )
    .unwrap();
    golden::assert_matches("request-catalog-scope.json", &golden::pretty(&request));
    let values = &serde_json::to_value(&request).unwrap()["filters"]["values"];
    assert_eq!(values["campuses"], serde_json::json!(["NB", "NK"]));
    // Without --campus, no campus is named: the instance takes every campus
    // it offers for the term, as it does for a search.
    let args = parsed(&["catalog", "core-codes", "--term", "fall-2026"]);
    let request = catalog::scope_request(
        checking_term(&args.term("--term")),
        &args.campuses("--campus"),
    )
    .unwrap();
    let values = &serde_json::to_value(&request).unwrap()["filters"]["values"];
    assert_eq!(values["term"], "92026");
    assert_eq!(values["campuses"], serde_json::json!([]));
    // More campuses than the contract takes are refused before anything is
    // sent, naming the option.
    let many: Vec<bcsp_contracts::CampusCode> = (0..=bcsp_contracts::MAX_FILTER_VALUES_PER_FIELD)
        .map(|index| bcsp_contracts::CampusCode::try_from(format!("C{index:03}")).unwrap())
        .collect();
    let error = catalog::scope_request(TermId::try_from("92026").unwrap(), &many)
        .expect_err("too many campuses");
    assert_eq!(error.code_name(), "USAGE_ERROR");
    assert_eq!(error.details()[0]["name"], "--campus");
}

#[test]
fn the_open_status_requests_match_their_golden() {
    let args = parsed(&[
        "open",
        "status",
        "92026/NB/09223",
        "92026/nk/00010",
        "fall-2026/NB/09223",
        "92026/NB/09224",
    ]);
    let keys: Vec<SectionKey> = args
        .positional_values()
        .iter()
        .map(|value| match value {
            Value::SectionKey(key) => key.key(checking_term(&key.term)),
            other => panic!("{other:?}"),
        })
        .collect();
    let keys = open::unique_keys(keys);
    assert_eq!(keys.len(), 3, "a key given twice is asked once");
    let requests = open::batch_requests(&keys);
    assert!(requests.iter().all(|request| request.is_valid()));
    golden::assert_matches("request-open-batch-status.json", &golden::pretty(&requests));

    // More keys of one term and campus than one request takes.
    let many: Vec<SectionKey> = (0..1_100)
        .map(|index| SectionKey::try_new("92026", "NB", &format!("{index:05}")).unwrap())
        .collect();
    let requests = open::batch_requests(&many);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.section_keys.len())
            .collect::<Vec<_>>(),
        [510, 510, 80]
    );
    assert!(requests.iter().all(|request| request.is_valid()));
}

/// Every filter field of the query contract is set by exactly one option of
/// each search command, so a field added to the contract fails this test
/// until it has an option.
#[test]
fn every_filter_field_has_exactly_one_option() {
    assert_eq!(FilterFieldId::ALL.len(), FILTER_FIELD_COUNT);
    assert_eq!(FILTER_FIELD_COUNT, 18);
    for path in ["courses search", "sections search"] {
        let command: &CommandSpec = spec::commands()
            .iter()
            .find(|command| command.path() == path)
            .expect("the command");
        for field in FilterFieldId::ALL {
            let options: Vec<&str> = command
                .options
                .iter()
                .filter(|option| option.filter_field == Some(*field))
                .map(|option| option.name)
                .collect();
            assert_eq!(options.len(), 1, "{path}: {field} is set by {options:?}");
        }
        let fields: BTreeSet<FilterFieldId> = command
            .options
            .iter()
            .filter_map(|option| option.filter_field)
            .collect();
        assert_eq!(fields.len(), FILTER_FIELD_COUNT, "{path}");
        assert!(
            command
                .options
                .iter()
                .any(|option| option.name == "--include-incomplete"),
            "{path}: includeIncomplete has an option"
        );
    }
    // Each option sets the field the request then carries.
    let neutral = course_request(&["courses", "search", "--term", "92026"]);
    let filtered = course_request(&[
        "courses",
        "search",
        "--term",
        "92026",
        "--include-incomplete",
        "prerequisite",
    ]);
    assert_ne!(neutral, filtered);
    assert_eq!(
        filtered["filters"]["values"]["includeIncomplete"]["prerequisite"],
        true
    );
}

#[test]
fn the_page_size_is_bounded_as_the_contract_bounds_it() {
    for path in ["courses search", "sections search"] {
        let command = spec::commands()
            .iter()
            .find(|command| command.path() == path)
            .unwrap();
        let option = command.option("--page-size").unwrap();
        assert_eq!(
            parse_value(option, option.min.unwrap()),
            Ok(Value::Integer(1))
        );
        assert_eq!(
            parse_value(option, option.max.unwrap()),
            Ok(Value::Integer(u64::from(MAX_PAGE_SIZE)))
        );
    }
    assert!(PageRequestV1::try_new(1, 0).is_err());
    assert!(PageRequestV1::try_new(1, MAX_PAGE_SIZE + 1).is_err());
    assert!(PageRequestV1::try_new(1, MAX_PAGE_SIZE).is_ok());
    for size in ["0", "201"] {
        let words: Vec<String> = ["courses", "search", "--term", "92026", "--page-size", size]
            .iter()
            .map(|word| (*word).to_owned())
            .collect();
        let (command, rest) = resolve(words).unwrap();
        let error = parse(command, rest).expect_err("refused");
        assert_eq!(error.code_name(), "USAGE_ERROR", "{size}");
        assert_eq!(error.exit(), ExitStatus::Usage);
    }
}

#[test]
fn filters_the_contract_refuses_are_a_usage_error_naming_the_option() {
    for (words, argument) in [
        (
            &[
                "courses",
                "search",
                "--term",
                "92026",
                "--course-number-band",
                "150",
            ][..],
            "--course-number-band",
        ),
        (
            &["sections", "search", "--term", "92026", "--index", "1234"][..],
            "--index",
        ),
        (
            &["courses", "search", "--term", "92026", "--keyword", "!!"][..],
            "--keyword",
        ),
        (
            &["courses", "search", "--term", "92026", "--subject", " 198"][..],
            "--subject",
        ),
    ] {
        let args = parsed(words);
        let error = FilterDraft::from_args(&args).expect_err("refused");
        assert_eq!(error.code_name(), "USAGE_ERROR", "{words:?}");
        assert!(
            error
                .details()
                .iter()
                .any(|detail| detail["kind"] == "ARGUMENT" && detail["name"] == argument),
            "{words:?}: {:?}",
            error.details()
        );
    }
    // 33 keywords are one too many.
    let mut words = vec!["courses", "search", "--term", "92026"];
    let keywords: Vec<String> = (0..33).map(|index| format!("word{index}")).collect();
    for keyword in &keywords {
        words.push("--keyword");
        words.push(keyword);
    }
    let error = FilterDraft::from_args(&parsed(&words)).expect_err("too many keywords");
    assert_eq!(error.code_name(), "USAGE_ERROR");
    // A value with spaces is one keyword per word.
    let request = course_request(&[
        "courses",
        "search",
        "--term",
        "92026",
        "--keyword",
        "Data  structures",
    ]);
    assert_eq!(
        request["filters"]["values"]["keywords"],
        serde_json::json!(["Data", "structures"])
    );
    // --query is for keyword and instructor only.
    let args = parsed(&[
        "filters",
        "options",
        "exam-code",
        "--term",
        "92026",
        "--campus",
        "NB",
        "--query",
        "A",
    ]);
    let error =
        filters::options_request(&args, TermId::try_from("92026").unwrap()).expect_err("refused");
    assert!(
        error
            .details()
            .iter()
            .any(|detail| detail["name"] == "--query")
    );
}

#[test]
fn current_and_next_are_read_from_the_term_window() {
    let window = ServiceTermWindowV2 {
        current_term: TermId::try_from("92026").unwrap(),
        next_term: TermId::try_from("02027").unwrap(),
        visible_terms: vec![ServiceVisibleTermV2 {
            term: TermId::try_from("92026").unwrap(),
            relative_offset: 0,
            publication: ServiceTermPublicationV2::Published,
            auto_managed: true,
            manual_pull_allowed: false,
            watchable: true,
        }],
    };
    assert_eq!(resolve_term(&TermArg::Current, &window).as_str(), "92026");
    assert_eq!(resolve_term(&TermArg::Next, &window).as_str(), "02027");
    let given = TermArg::Id(TermId::try_from("72026").unwrap());
    assert_eq!(resolve_term(&given, &window).as_str(), "72026");
    // A key's term takes the same forms.
    let args = parsed(&["open", "status", "next/cm/00001"]);
    let Value::SectionKey(key) = &args.positional_values()[0] else {
        panic!("a section key")
    };
    assert_eq!(
        key.key(resolve_term(&key.term, &window)).to_string(),
        "02027/CM/00001"
    );
}

#[test]
fn both_location_modes_reach_the_filter_contract() {
    for (words, wire) in [
        (vec!["--location-mode", "ANY_MEETING"], "ANY_MEETING"),
        (
            vec!["--location-mode", "all-required-meetings"],
            "ALL_REQUIRED_MEETINGS",
        ),
        (vec![], "ANY_MEETING"),
    ] {
        let mut input = vec!["courses", "search", "--term", "92026", "--location", "CAC"];
        input.extend(words);
        let request = course_request(&input);
        assert_eq!(
            request["filters"]["values"]["meetingLocations"]["mode"], wire,
            "{request}"
        );
    }
}
