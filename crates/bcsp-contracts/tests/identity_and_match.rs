use std::collections::BTreeSet;

use bcsp_contracts::{
    MatchExplanation, MatchExplanationError, MatchOutcome, MatchReason, MatchReasonCode,
    ReasonField, SectionKey,
};

#[test]
fn complete_section_key_prevents_cross_scope_collisions() {
    let local = SectionKey::try_new("T2026F", "CAMPUS_A", "00001").unwrap();
    let other_campus = SectionKey::try_new("T2026F", "CAMPUS_B", "00001").unwrap();
    let other_term = SectionKey::try_new("T2026S", "CAMPUS_A", "00001").unwrap();

    let other_index = SectionKey::try_new("T2026F", "CAMPUS_A", "00002").unwrap();
    let same: SectionKey = "T2026F/CAMPUS_A/00001".parse().unwrap();
    assert_eq!(local, same);
    assert_eq!(same, local);
    for different in [&other_term, &other_campus, &other_index] {
        assert_ne!(&local, different);
        assert_ne!(different, &local);
    }
    assert_eq!(local.index(), other_campus.index());
    assert_eq!(local.index(), other_term.index());
    assert_eq!(
        BTreeSet::from([&local, &same, &other_campus, &other_term, &other_index]).len(),
        4
    );
    assert_eq!(local.to_string(), "T2026F/CAMPUS_A/00001");
    assert_eq!(local.to_string().parse::<SectionKey>().unwrap(), local);
}

#[test]
fn explanation_invariants_are_stable() {
    let reason = MatchReason::new(
        MatchReasonCode::MissingReliableData,
        ReasonField::try_from("FLT-S03").unwrap(),
    );
    let value = MatchExplanation::try_new(MatchOutcome::Uncertain, vec![reason]).unwrap();
    assert_eq!(value.outcome(), MatchOutcome::Uncertain);
    assert_eq!(value.reasons().len(), 1);
    assert_eq!(value.reasons()[0].field().as_str(), "FLT-S03");

    assert_eq!(
        MatchExplanation::try_new(
            MatchOutcome::Match,
            vec![MatchReason::new(
                MatchReasonCode::UnknownValue,
                ReasonField::try_from("FLT-S03").unwrap(),
            )],
        )
        .unwrap_err(),
        MatchExplanationError::MatchHasReasons
    );
    assert_eq!(
        MatchExplanation::try_new(MatchOutcome::Uncertain, Vec::new()).unwrap_err(),
        MatchExplanationError::UncertainReasonContract
    );
    assert_eq!(
        MatchExplanation::try_new(
            MatchOutcome::NoMatch,
            vec![MatchReason::new(
                MatchReasonCode::UnknownValue,
                ReasonField::try_from("FLT-S03").unwrap(),
            )],
        )
        .unwrap_err(),
        MatchExplanationError::NoMatchReasonContract
    );
}
