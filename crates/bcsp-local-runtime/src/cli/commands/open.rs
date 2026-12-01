//! `open status KEY...`.

use bcsp_application::PRODUCT_OPEN_BATCH_STATUS_PATH;
use bcsp_contracts::{
    MAX_OPEN_BATCH_STATUS_SECTIONS, OpenBatchKey, OpenBatchStatusRequestV1, OpenBatchStatusV1,
    SectionKey, TermCampusKey,
};

use super::query::{full_view, respond};
use crate::cli::args::Value;
use crate::cli::input::SectionKeyArg;
use crate::cli::output::{CliError, CliErrorCode, Payload, Response};
use crate::cli::project;
use crate::cli::{Invocation, Progress};

/// Each key once, in the order first given.
pub(super) fn unique_keys(keys: Vec<SectionKey>) -> Vec<SectionKey> {
    let mut unique: Vec<SectionKey> = Vec::with_capacity(keys.len());
    for key in keys {
        if !unique.contains(&key) {
            unique.push(key);
        }
    }
    unique
}

/// One request for each term and campus, in the order the keys first name
/// them; a term and campus with more keys than one request takes is asked
/// in several.
pub(super) fn batch_requests(keys: &[SectionKey]) -> Vec<OpenBatchStatusRequestV1> {
    let mut groups: Vec<(TermCampusKey, Vec<SectionKey>)> = Vec::new();
    for key in keys {
        let target = key.target();
        match groups.iter_mut().find(|(seen, _)| *seen == target) {
            Some((_, members)) => members.push(key.clone()),
            None => groups.push((target, vec![key.clone()])),
        }
    }
    groups
        .into_iter()
        .flat_map(|(target, members)| {
            members
                .chunks(MAX_OPEN_BATCH_STATUS_SECTIONS)
                .map(|chunk| {
                    OpenBatchStatusRequestV1::new(
                        OpenBatchKey::from(target.clone()),
                        chunk.to_vec(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

pub(super) fn status(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let args = &invocation.args;
    let keys: Vec<SectionKeyArg> = args
        .positional_values()
        .iter()
        .map(|value| match value {
            Value::SectionKey(key) => key.clone(),
            other => panic!("KEY is not a section key: {other:?}"),
        })
        .collect();
    let full = full_view(args);
    respond(invocation, progress, |query, progress| {
        let mut requested = Vec::with_capacity(keys.len());
        for key in &keys {
            let term = query.term(&key.term, progress)?;
            requested.push(key.key(term));
        }
        let requested = unique_keys(requested);
        let mut answers: Vec<OpenBatchStatusV1> = Vec::new();
        for request in batch_requests(&requested) {
            if !request.is_valid() {
                return Err(CliError::cli(
                    CliErrorCode::Internal,
                    "an open status request was built that the contract does not accept",
                ));
            }
            let term = request.batch.target().term().clone();
            answers.push(query.post(PRODUCT_OPEN_BATCH_STATUS_PATH, &request, &term, progress)?);
        }
        let at = query.evaluate();
        let summary = project::open_status(&requested, &answers, at);
        if summary.found_none() {
            return Err(CliError::cli(
                CliErrorCode::SectionsNotFound,
                format!(
                    "the course data contains none of the {} section(s) asked about",
                    requested.len()
                ),
            )
            .with_data(serde_json::json!({ "notFound": summary.not_found() })));
        }
        Ok(if full {
            Payload::plain(answers)
        } else {
            Payload::list(summary)
        })
    })
}
