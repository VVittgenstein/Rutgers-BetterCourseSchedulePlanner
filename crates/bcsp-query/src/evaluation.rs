use std::collections::BTreeSet;

use bcsp_contracts::{MatchExplanation, MatchOutcome, MatchReason, MatchReasonCode, ReasonField};

/// One predicate or aggregate result with stable, contract-valid reasons.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PredicateEvaluation {
    outcome: MatchOutcome,
    reasons: Vec<MatchReason>,
}

impl PredicateEvaluation {
    pub fn matched() -> Self {
        Self {
            outcome: MatchOutcome::Match,
            reasons: Vec::new(),
        }
    }

    pub fn uncertain(field: &'static str, code: MatchReasonCode) -> Self {
        debug_assert!(!code.is_known_mismatch());
        Self {
            outcome: MatchOutcome::Uncertain,
            reasons: vec![stable_reason(field, code)],
        }
    }

    pub fn no_match(field: &'static str) -> Self {
        Self {
            outcome: MatchOutcome::NoMatch,
            reasons: vec![stable_reason(field, MatchReasonCode::KnownMismatch)],
        }
    }

    pub const fn outcome(&self) -> MatchOutcome {
        self.outcome
    }

    pub fn reasons(&self) -> &[MatchReason] {
        &self.reasons
    }

    pub fn into_explanation(self) -> MatchExplanation {
        MatchExplanation::try_new(self.outcome, self.reasons)
            .expect("query evaluation always creates a contract-valid explanation")
    }
}

/// Three-valued AND. An empty set is the inactive-dimension identity MATCH.
pub fn and_all(evaluations: impl IntoIterator<Item = PredicateEvaluation>) -> PredicateEvaluation {
    let evaluations = evaluations.into_iter().collect::<Vec<_>>();
    if evaluations
        .iter()
        .any(|evaluation| evaluation.outcome == MatchOutcome::NoMatch)
    {
        aggregate(MatchOutcome::NoMatch, evaluations, false)
    } else if evaluations
        .iter()
        .any(|evaluation| evaluation.outcome == MatchOutcome::Uncertain)
    {
        aggregate(MatchOutcome::Uncertain, evaluations, false)
    } else {
        PredicateEvaluation::matched()
    }
}

/// Three-valued OR for an active dimension. An empty set is neutral MATCH,
/// because no selected values means that the dimension is inactive.
pub fn or_active(
    evaluations: impl IntoIterator<Item = PredicateEvaluation>,
) -> PredicateEvaluation {
    let evaluations = evaluations.into_iter().collect::<Vec<_>>();
    if evaluations.is_empty()
        || evaluations
            .iter()
            .any(|evaluation| evaluation.outcome == MatchOutcome::Match)
    {
        PredicateEvaluation::matched()
    } else if evaluations
        .iter()
        .any(|evaluation| evaluation.outcome == MatchOutcome::Uncertain)
    {
        // Known mismatches from other OR branches do not explain an uncertain
        // aggregate and are not valid UNCERTAIN reasons on the wire.
        aggregate(MatchOutcome::Uncertain, evaluations, true)
    } else {
        aggregate(MatchOutcome::NoMatch, evaluations, false)
    }
}

fn aggregate(
    outcome: MatchOutcome,
    evaluations: Vec<PredicateEvaluation>,
    uncertainty_only: bool,
) -> PredicateEvaluation {
    let mut seen = BTreeSet::new();
    let mut reasons = Vec::new();
    for reason in evaluations
        .into_iter()
        .flat_map(|evaluation| evaluation.reasons)
        .filter(|reason| !uncertainty_only || !reason.code().is_known_mismatch())
    {
        let key = (
            reason.code().wire_name(),
            reason.field().as_str().to_owned(),
        );
        if seen.insert(key) {
            reasons.push(reason);
        }
    }
    reasons.sort_by(|left, right| {
        left.field()
            .as_str()
            .cmp(right.field().as_str())
            .then_with(|| left.code().wire_name().cmp(right.code().wire_name()))
    });
    PredicateEvaluation { outcome, reasons }
}

fn stable_reason(field: &'static str, code: MatchReasonCode) -> MatchReason {
    MatchReason::new(
        code,
        ReasonField::try_from(field).expect("query reason fields are compile-time contract IDs"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn truth_tables_and_reason_contracts_are_preserved() {
        let values = [
            PredicateEvaluation::matched(),
            PredicateEvaluation::uncertain("FLT-S06", MatchReasonCode::Tba),
            PredicateEvaluation::no_match("FLT-S03"),
        ];

        assert_eq!(and_all(values.clone()).outcome(), MatchOutcome::NoMatch);
        let uncertain = or_active(values[1..].iter().cloned());
        assert_eq!(uncertain.outcome(), MatchOutcome::Uncertain);
        assert!(
            uncertain
                .reasons()
                .iter()
                .all(|reason| !reason.code().is_known_mismatch())
        );
        assert_eq!(or_active(std::iter::empty()).outcome(), MatchOutcome::Match);
        assert_eq!(and_all(std::iter::empty()).outcome(), MatchOutcome::Match);
        let _ = and_all(values).into_explanation();
    }

    fn predicate() -> impl Strategy<Value = PredicateEvaluation> {
        let fields =
            prop::sample::select(vec!["FLT-C03", "FLT-C05", "FLT-S03", "FLT-S06", "FLT-S09"]);
        let codes = prop::sample::select(vec![
            MatchReasonCode::Tba,
            MatchReasonCode::UnknownValue,
            MatchReasonCode::ConflictingEvidence,
        ]);
        prop_oneof![
            Just(PredicateEvaluation::matched()),
            fields.clone().prop_map(PredicateEvaluation::no_match),
            (fields, codes).prop_map(|(field, code)| PredicateEvaluation::uncertain(field, code)),
        ]
    }

    fn rank(value: &PredicateEvaluation) -> u8 {
        match value.outcome() {
            MatchOutcome::NoMatch => 0,
            MatchOutcome::Uncertain => 1,
            MatchOutcome::Match => 2,
        }
    }

    proptest! {
        #[test]
        fn three_value_laws_hold_over_composed_clauses(
            clauses in prop::collection::vec(prop::collection::vec(predicate(), 0..8), 3..15),
        ) {
            let expected = clauses
                .iter()
                .map(|clause| clause.iter().map(rank).max().unwrap_or(2))
                .min()
                .unwrap();
            let values: Vec<_> = clauses.into_iter().map(or_active).collect();
            let full = and_all(values.clone());
            prop_assert_eq!(rank(&full), expected);
            prop_assert_eq!(and_all(values.iter().cloned().rev()), full);
            let [a, b, c] = [
                values[0].clone(),
                values[1].clone(),
                and_all(values[2..].iter().cloned()),
            ];
            let and = |l: &PredicateEvaluation, r: &PredicateEvaluation| and_all([l.clone(), r.clone()]);
            let or = |l: &PredicateEvaluation, r: &PredicateEvaluation| or_active([l.clone(), r.clone()]);
            prop_assert_eq!(and(&a, &b), and(&b, &a));
            prop_assert_eq!(or(&a, &b), or(&b, &a));
            prop_assert_eq!(and(&and(&a, &b), &c), and(&a, &and(&b, &c)));
            prop_assert_eq!(or(&or(&a, &b), &c), or(&a, &or(&b, &c)));
            prop_assert_eq!(rank(&and(&a, &or(&a, &b))), rank(&a));
            prop_assert_eq!(rank(&or(&a, &and(&a, &b))), rank(&a));
            prop_assert_eq!(rank(&and(&a, &PredicateEvaluation::no_match("FLT-C03"))), 0);
            prop_assert_eq!(rank(&or(&a, &PredicateEvaluation::matched())), 2);
            let (lower, higher) = if rank(&a) <= rank(&b) {
                (&a, &b)
            } else {
                (&b, &a)
            };
            prop_assert!(rank(&and(lower, &c)) <= rank(&and(higher, &c)));
            prop_assert!(rank(&or(lower, &c)) <= rank(&or(higher, &c)));
        }
    }
}
