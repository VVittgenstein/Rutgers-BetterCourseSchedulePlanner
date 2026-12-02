use bcsp_application::{
    PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH, PRODUCT_FILTER_SCHEMA_PATH, PRODUCT_OPEN_STATUS_PATH,
};
use bcsp_contracts::{
    DynamicFilterValidationRequestV3, DynamicFilterValidationResponseV3, FilterSchemaV1,
    OpenBatchKey, OpenRefreshStatusV1, OpenStatusRequestV1, TermCampusKey,
};
use bcsp_local_user_state::{EpisodeHistorySummary, HistoryPage, StoredSettings};
use serde_json::json;

use super::query::{FilterDraft, refuse, respond};
use crate::cli::{
    Invocation, Progress, args,
    output::{Payload, Response},
    spec::CommandId,
};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TermPull {
    #[serde(deserialize_with = "pull_version")]
    contract_version: u16,
    term: bcsp_contracts::TermId,
    disposition: PullDisposition,
    target_count: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum PullDisposition {
    Enqueued,
    AlreadyRequested,
    AlreadyReady,
}

fn pull_version<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    let v = <u16 as serde::Deserialize>::deserialize(d)?;
    if v == 1 {
        Ok(v)
    } else {
        Err(serde::de::Error::custom(
            "unsupported term pull contract version",
        ))
    }
}

fn history_time(at: bcsp_local_user_state::UnixMillis) -> Option<String> {
    let nanos = i128::from(at.get()) * 1_000_000;
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

pub(super) fn run(call: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let id = call.args.spec().id;
    let full = call.args.accepts("--view") && call.args.choice("--view") == "full";
    let filters = if id == CommandId::FiltersValidate {
        match FilterDraft::from_args(&call.args) {
            Ok(filters) => Some(filters),
            Err(error) => return refuse(&call.args, error),
        }
    } else {
        None
    };
    respond(call, progress, |q, p| {
        Ok(match id {
            CommandId::FiltersValidate => {
                let filters = filters.expect("parsed filter draft");
                let term = q.term(filters.term(), p)?;
                let body = DynamicFilterValidationRequestV3::new(filters.filters(term.clone())?);
                Payload::plain(q.post::<_, DynamicFilterValidationResponseV3>(
                    PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
                    &body,
                    &term,
                    p,
                )?)
            }
            CommandId::FiltersSchema => Payload::plain(q.client.get_data::<FilterSchemaV1>(
                PRODUCT_FILTER_SCHEMA_PATH,
                q.policy,
                p,
            )?),
            CommandId::OpenTarget => {
                let term = q.term(&call.args.term("--term"), p)?;
                let target =
                    TermCampusKey::new(term.clone(), call.args.campuses("--campus").remove(0));
                let body = OpenStatusRequestV1::new(OpenBatchKey::from(target));
                Payload::plain(q.post::<_, OpenRefreshStatusV1>(
                    PRODUCT_OPEN_STATUS_PATH,
                    &body,
                    &term,
                    p,
                )?)
            }
            CommandId::TermsPull => {
                q.client.instance().require_verified()?;
                let args::Value::Term(term) = &call.args.positional_values()[0] else {
                    unreachable!()
                };
                let term = q.term(term, p)?;
                let answer: TermPull = q.client.post_data(
                    "/api/v1/local/terms/pull",
                    &json!({"contractVersion":1,"term":term}),
                    q.policy,
                    p,
                )?;
                if full {
                    Payload::plain(answer)
                } else {
                    Payload::plain(
                        json!({"term":answer.term, "disposition":answer.disposition, "targetCount":answer.target_count}),
                    )
                }
            }
            CommandId::History => {
                let page: HistoryPage<EpisodeHistorySummary> =
                    q.client.get_data("/api/v1/local/history", q.policy, p)?;
                if full {
                    Payload::plain(page)
                } else {
                    let items: Vec<_> = page
                        .items
                        .iter()
                        .map(|row| {
                            json!({
                                "section": row.identity.section_key.to_string(),
                                "episodeId": row.identity.episode_id,
                                "state": row.state,
                                "mode": row.mode,
                                "firstObservedAt": history_time(row.first_observed_at),
                                "lastObservedAt": history_time(row.last_observed_at),
                                "audibleCount": row.audible_count,
                                "actionCount": row.action_count,
                                "observationCount": row.observation_count,
                            })
                        })
                        .collect();
                    Payload::array(
                        json!({"items":items, "offset":page.offset, "limit":page.limit, "total":page.total}),
                        "items",
                    )
                }
            }
            CommandId::SettingsGet => {
                let settings: StoredSettings =
                    q.client.get_data("/api/v1/local/settings", q.policy, p)?;
                if full {
                    Payload::plain(settings)
                } else {
                    Payload::plain(settings.value)
                }
            }
            _ => unreachable!(),
        })
    })
}
