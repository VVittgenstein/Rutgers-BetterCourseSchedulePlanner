use std::collections::BTreeSet;

use bcsp_contracts::{
    AvailabilityWindowV1, CampusCode, CatalogSubjectCode, CreditRangeV1, FilterRequestV1,
    FilterSearchTextV1, FilterTokenV1, FilterValueError, FilterValuesInputV1, LiveOpenStateV1,
    MAX_AVAILABILITY_WINDOWS, MAX_FILTER_VALUES_PER_FIELD, MAX_TOTAL_FILTER_VALUES,
    NormalizedFilterValuesV1, SectionIndex, TermId, UserModalityV3, UserSynchronicityV3, WeekdayV1,
};
use proptest::prelude::*;

fn input() -> FilterValuesInputV1 {
    FilterValuesInputV1::for_term(TermId::try_from("92026").unwrap())
}

fn canonical_input(values: &NormalizedFilterValuesV1) -> FilterValuesInputV1 {
    FilterValuesInputV1 {
        term: values.term().clone(),
        campuses: values.campuses().to_vec(),
        subjects: values.subjects().to_vec(),
        text: values.keywords().cloned(),
        course_number_bands: values.course_number_bands().to_vec(),
        levels: values.levels().to_vec(),
        credits: values.credits().cloned(),
        core: values.core().clone(),
        prerequisite: values.prerequisite(),
        section_indexes: values.section_indexes().to_vec(),
        open_statuses: values.open_statuses().to_vec(),
        modalities: values.modalities().to_vec(),
        synchronicities: values.synchronicities().to_vec(),
        instructors: values.instructors().to_vec(),
        availability: values.availability().to_vec(),
        meeting_locations: values.meeting_locations().clone(),
        exam_codes: values.exam_codes().to_vec(),
        permission: values.permission(),
        include_incomplete: values.include_incomplete(),
    }
}

fn tokens(prefix: &'static str) -> impl Strategy<Value = Vec<FilterTokenV1>> {
    prop::collection::vec((0..10_000u16, 1..5usize), 0..12).prop_map(move |items| {
        items
            .into_iter()
            .flat_map(|(n, spaces)| {
                let name = format!("{prefix}{n}{}Tag", " ".repeat(spaces));
                [name.clone(), name.to_ascii_uppercase(), name]
            })
            .map(|name| FilterTokenV1::try_from(name).unwrap())
            .collect()
    })
}

fn uppercase_set(tokens: &[FilterTokenV1]) -> BTreeSet<String> {
    tokens
        .iter()
        .map(|token| token.as_str().to_ascii_uppercase())
        .collect()
}

fn check_token_fields(
    canonical: &NormalizedFilterValuesV1,
    raw: &FilterValuesInputV1,
) -> Result<(), TestCaseError> {
    for (output, input) in [
        (canonical.levels(), raw.levels.as_slice()),
        (canonical.exam_codes(), raw.exam_codes.as_slice()),
        (canonical.core().codes.as_slice(), raw.core.codes.as_slice()),
        (
            canonical.meeting_locations().locations.as_slice(),
            raw.meeting_locations.locations.as_slice(),
        ),
    ] {
        let expected = uppercase_set(input);
        prop_assert!(
            output
                .iter()
                .map(FilterTokenV1::as_str)
                .eq(expected.iter().map(String::as_str))
        );
    }
    let names: BTreeSet<_> = raw
        .instructors
        .iter()
        .map(|token| {
            token
                .as_str()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    prop_assert!(
        canonical
            .instructors()
            .iter()
            .map(FilterTokenV1::as_str)
            .eq(names.iter().map(String::as_str))
    );
    Ok(())
}

proptest! {
    #[test]
    fn request_normalization_is_idempotent_and_order_independent(
        (levels, exams, instructors, core_codes, locations) in (
            tokens("level"), tokens("exam"), tokens("teacher"), tokens("core"), tokens("location")
        ),
        flags in any::<[bool; 7]>(),
        term_year in 2020..2080u16,
        keywords in prop::collection::vec(0..1000u16, 0..12),
        bands in prop::collection::vec(0..=42_949_671u32, 0..25),
        windows in prop::collection::vec((0..1440u16, 1..=1440u16), 0..18),
        campuses in prop::collection::vec(prop::sample::select(vec!["CM", "NB", "NK"]), 0..15),
        sections in prop::collection::vec(0..100_000u32, 0..22),
        subjects in prop::collection::vec(0..1000u16, 0..12),
        open in prop::collection::vec(prop::sample::select(vec![LiveOpenStateV1::Open, LiveOpenStateV1::Closed, LiveOpenStateV1::Unknown]), 0..6),
        modalities in prop::collection::vec(prop::sample::select(vec![UserModalityV3::Online, UserModalityV3::Hybrid, UserModalityV3::OnCampusOrInPerson]), 0..6),
        sync in prop::collection::vec(prop::sample::select(vec![UserSynchronicityV3::Sync, UserSynchronicityV3::Async, UserSynchronicityV3::Mixed]), 0..6),
        credit_bounds in prop::option::of((0..1000u32, 0..1000u32)),
    ) {
        let mut raw = FilterValuesInputV1::for_term(TermId::try_from(format!("9{term_year}")).unwrap());
        raw.campuses = campuses
            .iter()
            .map(|name| CampusCode::try_from(*name).unwrap())
            .collect();
        raw.course_number_bands = bands.iter().map(|band| band * 100).collect();
        raw.availability = windows
            .iter()
            .map(|&(start, length)| {
                AvailabilityWindowV1::try_new(WeekdayV1::Monday, start, (start + length).min(1440))
                    .unwrap()
            })
            .collect();
        raw.levels = levels;
        raw.exam_codes = exams;
        raw.instructors = instructors;
        raw.core.codes = core_codes;
        raw.meeting_locations.locations = locations;
        if flags[0] {
            raw.core.mode = bcsp_contracts::FilterSetModeV1::All;
        }
        if flags[1] {
            raw.meeting_locations.mode =
                bcsp_contracts::MeetingLocationMatchModeV2::AllRequiredMeetings;
        }
        if flags[2] {
            raw.permission = bcsp_contracts::PermissionFilterV1::Required;
        }
        if flags[3] {
            raw.prerequisite = bcsp_contracts::PrerequisiteFilterV1::Has;
        }
        raw.include_incomplete = bcsp_contracts::IncludeIncompleteV3 {
            prerequisite: flags[4],
            modality: flags[5],
            synchronicity: flags[6],
        };
        raw.section_indexes = sections
            .iter()
            .map(|n| SectionIndex::try_from(format!("{n:05}")).unwrap())
            .collect();
        raw.subjects = subjects
            .iter()
            .map(|n| CatalogSubjectCode::try_from(format!("{n:03}")).unwrap())
            .collect();
        raw.text = (!keywords.is_empty()).then(|| {
            FilterSearchTextV1::try_from_keywords(keywords.iter().map(|n| format!("topic{n}"))).unwrap()
        });
        raw.open_statuses = open;
        raw.modalities = modalities;
        raw.synchronicities = sync;
        raw.credits =
            credit_bounds.map(|(a, b)| CreditRangeV1::try_new(Some(a.min(b)), Some(a.max(b))).unwrap());
        let canonical = NormalizedFilterValuesV1::try_new(raw.clone()).unwrap();
        check_token_fields(&canonical, &raw)?;
        prop_assert_eq!(canonical.term(), &raw.term);
        prop_assert_eq!(canonical.core().mode, raw.core.mode);
        prop_assert_eq!(
            canonical.meeting_locations().mode,
            raw.meeting_locations.mode
        );
        prop_assert_eq!(canonical.prerequisite(), raw.prerequisite);
        prop_assert_eq!(canonical.permission(), raw.permission);
        prop_assert_eq!(canonical.include_incomplete(), raw.include_incomplete);
        macro_rules! check_set {
            ($field:ident) => {
                prop_assert!(
                    canonical
                        .$field()
                        .iter()
                        .eq(raw.$field.iter().collect::<BTreeSet<_>>())
                );
            };
        }
        check_set!(subjects);
        check_set!(section_indexes);
        check_set!(open_statuses);
        check_set!(modalities);
        check_set!(synchronicities);
        prop_assert_eq!(canonical.credits(), raw.credits.as_ref());
        prop_assert_eq!(canonical.keywords(), raw.text.as_ref());
        let expected_bands: BTreeSet<_> = raw.course_number_bands.iter().copied().collect();
        let expected_windows: BTreeSet<_> = raw.availability.iter().cloned().collect();
        let expected_campuses: BTreeSet<_> = raw.campuses.iter().cloned().collect();
        prop_assert!(
            canonical
                .course_number_bands()
                .iter()
                .eq(expected_bands.iter())
        );
        prop_assert!(canonical.availability().iter().eq(expected_windows.iter()));
        prop_assert!(canonical.campuses().iter().eq(expected_campuses.iter()));
        raw.levels.extend(raw.levels.clone().into_iter().rev());
        raw.instructors.reverse();
        raw.availability
            .extend(raw.availability.clone().into_iter().rev());
        raw.course_number_bands.reverse();
        raw.campuses.reverse();
        let request = FilterRequestV1::new(canonical);
        prop_assert_eq!(
            NormalizedFilterValuesV1::try_new(raw).unwrap(),
            request.values().clone()
        );
        let second = canonical_input(request.values());
        prop_assert_eq!(
            FilterRequestV1::new(NormalizedFilterValuesV1::try_new(second).unwrap()),
            request
        );
    }

    #[test]
    fn field_and_total_limits_count_distinct_normalized_values(
        size in 75..=105usize, offset in 0..90_000usize, minute in 0..1_300u16,
        window_count in 0..=70u16, valid_band in any::<bool>(), band in 0..42_949_672u32,
    ) {
        let mut raw = input();
        let field_tokens = |prefix: &str| {
            (offset..offset + size)
                .map(|value| FilterTokenV1::try_from(format!("{prefix}{value}")).unwrap())
                .collect::<Vec<_>>()
        };
        let levels = field_tokens("level");
        raw.section_indexes = (offset..offset + size)
            .map(|value| SectionIndex::try_from(format!("{value:05}")).unwrap())
            .collect();
        raw.levels = levels.iter().chain(levels.iter().rev()).cloned().collect();
        raw.core.codes = field_tokens("core");
        raw.exam_codes = field_tokens("exam");
        raw.instructors = field_tokens("teacher");
        raw.meeting_locations.locations = field_tokens("location");
        raw.availability = (minute..minute + window_count)
            .map(|start| AvailabilityWindowV1::try_new(WeekdayV1::Tuesday, start, start + 1).unwrap())
            .collect();
        raw.course_number_bands = vec![band * 100 + u32::from(!valid_band)];
        let actual = NormalizedFilterValuesV1::try_new(raw.clone());
        let window_count = usize::from(window_count);
        if size > MAX_FILTER_VALUES_PER_FIELD || window_count > MAX_AVAILABILITY_WINDOWS {
            prop_assert_eq!(actual.unwrap_err(), FilterValueError::TooManyFieldValues);
        } else if !valid_band {
            prop_assert_eq!(
                actual.unwrap_err(),
                FilterValueError::InvalidCourseNumberBand
            );
        } else if size * 6 + window_count + 1 > MAX_TOTAL_FILTER_VALUES {
            prop_assert_eq!(actual.unwrap_err(), FilterValueError::TooManyTotalValues);
        } else {
            let canonical = actual.unwrap();
            check_token_fields(&canonical, &raw)?;
            prop_assert_eq!(canonical.levels().len(), size);
            prop_assert_eq!(
                NormalizedFilterValuesV1::try_new(canonical_input(&canonical)).unwrap(),
                canonical
            );
        }
    }
}
