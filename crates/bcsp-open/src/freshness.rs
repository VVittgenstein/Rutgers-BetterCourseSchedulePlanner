use bcsp_contracts::{
    OpenFreshnessState, OpenFreshnessV1, OpenRefreshClassification, OpenSequence,
    OpenUncertaintyReason,
};
use thiserror::Error;
use time::{Duration, OffsetDateTime};

pub const OPEN_FRESHNESS_GRACE_SECONDS: i64 = 15;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LastValidOpenPoint {
    pub attempt_sequence: OpenSequence,
    pub observed_at: OffsetDateTime,
    pub completed_at: OffsetDateTime,
    pub requested_effective_interval_seconds: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LatestOpenAttemptPoint {
    pub attempt_sequence: OpenSequence,
    pub completed_at: OffsetDateTime,
    pub classification: OpenRefreshClassification,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum OpenFreshnessError {
    #[error("requested effective Open interval must be nonzero")]
    ZeroInterval,
    #[error("Open freshness timestamp is outside the supported range")]
    TimestampOverflow,
}

pub fn project_open_freshness(
    now: OffsetDateTime,
    last_valid: Option<LastValidOpenPoint>,
    latest_attempt: Option<LatestOpenAttemptPoint>,
    unavailable_reason: Option<OpenUncertaintyReason>,
) -> Result<OpenFreshnessV1, OpenFreshnessError> {
    let Some(last_valid) = last_valid else {
        return Ok(OpenFreshnessV1 {
            state: OpenFreshnessState::Unknown,
            observed_at: None,
            fresh_until: None,
            last_known_good_age_seconds: None,
            uncertainty: Some(unavailable_reason.unwrap_or(OpenUncertaintyReason::NeverObserved)),
        });
    };
    if last_valid.requested_effective_interval_seconds == 0 {
        return Err(OpenFreshnessError::ZeroInterval);
    }
    let lifetime_seconds = i64::from(last_valid.requested_effective_interval_seconds)
        .checked_mul(2)
        .and_then(|value| value.checked_add(OPEN_FRESHNESS_GRACE_SECONDS))
        .ok_or(OpenFreshnessError::TimestampOverflow)?;
    let fresh_until = last_valid
        .completed_at
        .checked_add(Duration::seconds(lifetime_seconds))
        .ok_or(OpenFreshnessError::TimestampOverflow)?;
    let age = now - last_valid.completed_at;
    let last_known_good_age_seconds = u64::try_from(age.whole_seconds().max(0)).unwrap_or(u64::MAX);

    let invalidation = latest_attempt
        .filter(|attempt| attempt.attempt_sequence > last_valid.attempt_sequence)
        .and_then(|attempt| invalidation_reason(attempt.classification));
    let (state, uncertainty) = if let Some(reason) = invalidation {
        (OpenFreshnessState::Stale, Some(reason))
    } else if now <= fresh_until {
        (OpenFreshnessState::Fresh, None)
    } else {
        (
            OpenFreshnessState::Stale,
            Some(OpenUncertaintyReason::StaleLastKnownGood),
        )
    };
    Ok(OpenFreshnessV1 {
        state,
        observed_at: Some(last_valid.observed_at),
        fresh_until: Some(fresh_until),
        last_known_good_age_seconds: Some(last_known_good_age_seconds),
        uncertainty,
    })
}

const fn invalidation_reason(
    classification: OpenRefreshClassification,
) -> Option<OpenUncertaintyReason> {
    match classification {
        OpenRefreshClassification::Failed => Some(OpenUncertaintyReason::LatestAttemptFailed),
        OpenRefreshClassification::UnsafeEmpty
        | OpenRefreshClassification::UnsafeZeroIntersection => {
            Some(OpenUncertaintyReason::LatestAttemptUnsafe)
        }
        OpenRefreshClassification::SuspectPartialSnapshot => {
            Some(OpenUncertaintyReason::SuspectPartialUpstream)
        }
        OpenRefreshClassification::StaleCatalogRace => {
            Some(OpenUncertaintyReason::StaleCatalogRace)
        }
        OpenRefreshClassification::InFlight
        | OpenRefreshClassification::ValidApplied
        | OpenRefreshClassification::ValidEmptyNoRows => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(seconds).expect("synthetic timestamp")
    }

    fn last_valid() -> LastValidOpenPoint {
        LastValidOpenPoint {
            attempt_sequence: OpenSequence::try_from(1).expect("sequence"),
            observed_at: at(100),
            completed_at: at(100),
            requested_effective_interval_seconds: 30,
        }
    }

    #[test]
    fn never_observed_is_unknown_without_invented_timestamps() {
        let value = project_open_freshness(at(100), None, None, None).expect("freshness");
        assert_eq!(value.state, OpenFreshnessState::Unknown);
        assert_eq!(value.observed_at, None);
        assert_eq!(value.fresh_until, None);
        assert_eq!(
            value.uncertainty,
            Some(OpenUncertaintyReason::NeverObserved)
        );
    }

    #[test]
    fn freshness_boundary_is_inclusive_and_age_is_honest() {
        let at_boundary =
            project_open_freshness(at(175), Some(last_valid()), None, None).expect("freshness");
        assert_eq!(at_boundary.state, OpenFreshnessState::Fresh);
        assert_eq!(at_boundary.last_known_good_age_seconds, Some(75));

        let after =
            project_open_freshness(at(176), Some(last_valid()), None, None).expect("freshness");
        assert_eq!(after.state, OpenFreshnessState::Stale);
        assert_eq!(
            after.uncertainty,
            Some(OpenUncertaintyReason::StaleLastKnownGood)
        );
    }

    #[test]
    fn later_failure_unsafe_or_catalog_race_immediately_invalidates_lkg() {
        for (classification, reason) in [
            (
                OpenRefreshClassification::Failed,
                OpenUncertaintyReason::LatestAttemptFailed,
            ),
            (
                OpenRefreshClassification::UnsafeEmpty,
                OpenUncertaintyReason::LatestAttemptUnsafe,
            ),
            (
                OpenRefreshClassification::UnsafeZeroIntersection,
                OpenUncertaintyReason::LatestAttemptUnsafe,
            ),
            (
                OpenRefreshClassification::StaleCatalogRace,
                OpenUncertaintyReason::StaleCatalogRace,
            ),
        ] {
            let value = project_open_freshness(
                at(110),
                Some(last_valid()),
                Some(LatestOpenAttemptPoint {
                    attempt_sequence: OpenSequence::try_from(2).expect("sequence"),
                    completed_at: at(105),
                    classification,
                }),
                None,
            )
            .expect("freshness");
            assert_eq!(value.state, OpenFreshnessState::Stale);
            assert_eq!(value.uncertainty, Some(reason));
        }
    }

    #[test]
    fn in_flight_attempt_does_not_discard_still_fresh_lkg() {
        let value = project_open_freshness(
            at(110),
            Some(last_valid()),
            Some(LatestOpenAttemptPoint {
                attempt_sequence: OpenSequence::try_from(2).expect("sequence"),
                completed_at: at(105),
                classification: OpenRefreshClassification::InFlight,
            }),
            None,
        )
        .expect("freshness");
        assert_eq!(value.state, OpenFreshnessState::Fresh);
        assert_eq!(value.uncertainty, None);
    }

    #[test]
    fn later_attempt_sequence_invalidates_even_when_wall_clock_does_not_advance() {
        for completed_at in [at(100), at(90)] {
            let value = project_open_freshness(
                at(110),
                Some(last_valid()),
                Some(LatestOpenAttemptPoint {
                    attempt_sequence: OpenSequence::try_from(2).expect("sequence"),
                    completed_at,
                    classification: OpenRefreshClassification::Failed,
                }),
                None,
            )
            .expect("freshness");
            assert_eq!(value.state, OpenFreshnessState::Stale);
            assert_eq!(
                value.uncertainty,
                Some(OpenUncertaintyReason::LatestAttemptFailed)
            );
        }
    }
    proptest::proptest! {
        #[test]
        fn only_a_valid_publication_renews_freshness_after_error_or_expiry(
            start in -2_000_000_000i64..2_000_000_000,
            events in proptest::collection::vec((
                proptest::sample::select(vec![
                    OpenRefreshClassification::Failed, OpenRefreshClassification::UnsafeEmpty,
                    OpenRefreshClassification::SuspectPartialSnapshot, OpenRefreshClassification::ValidEmptyNoRows,
                    OpenRefreshClassification::ValidApplied,
                ]),
                0..500i64, 1..3600u32, 0..90i64,
            ), 1..65),
        ) {
            let mut completed = at(start);
            let mut published: Option<LastValidOpenPoint> = None;
            for (step, (classification, lag, interval, latency)) in events.into_iter().enumerate() {
                completed += Duration::seconds(lag);
                let seq = OpenSequence::try_from(step as u64 + 1).unwrap();
                let valid = matches!(
                    classification,
                    OpenRefreshClassification::ValidEmptyNoRows | OpenRefreshClassification::ValidApplied
                );
                if valid {
                    published = Some(LastValidOpenPoint {
                        attempt_sequence: seq,
                        completed_at: completed,
                        observed_at: completed - Duration::seconds(latency),
                        requested_effective_interval_seconds: interval,
                    });
                }
                let latest = Some(LatestOpenAttemptPoint {
                    attempt_sequence: seq,
                    completed_at: completed,
                    classification,
                });
                let current = project_open_freshness(completed, published, latest, None).unwrap();
                let Some(last) = published else {
                    proptest::prop_assert_eq!(current.state, OpenFreshnessState::Unknown);
                    proptest::prop_assert!(current.fresh_until.is_none());
                    continue;
                };
                let deadline = last.completed_at
                    + Duration::seconds(2 * i64::from(last.requested_effective_interval_seconds) + 15);
                proptest::prop_assert_eq!(current.observed_at, Some(last.observed_at));
                proptest::prop_assert_eq!(current.fresh_until, Some(deadline));
                proptest::prop_assert_eq!(current.state == OpenFreshnessState::Fresh, valid);
                let later = project_open_freshness(
                    deadline.max(completed) + Duration::seconds(1),
                    published,
                    latest,
                    None,
                )
                .unwrap();
                proptest::prop_assert_eq!(later.state, OpenFreshnessState::Stale);
                proptest::prop_assert!(
                    later.last_known_good_age_seconds >= current.last_known_good_age_seconds
                );
            }
        }
    }
}
