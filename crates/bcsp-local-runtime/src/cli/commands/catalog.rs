//! `catalog subjects` and `catalog core-codes`: the dictionaries of the
//! instance's catalog discovery, filtered here.
//!
//! The discovery answer lists a dictionary only for a target whose course
//! data is ready, and lists the campuses of a term before their data is;
//! read alone, a target still being prepared would look like one with no
//! entries. So the term and campuses are first checked by the instance the
//! way a search checks them, with the same answers and the same waiting,
//! and only the targets that check accepts are listed.

use bcsp_application::{PRODUCT_CATALOG_DISCOVERY_PATH, PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH};
use bcsp_contracts::{
    CampusCode, CatalogDiscoveryRequestV1, CatalogDiscoveryResponseV1,
    DynamicFilterValidationRequestV3, DynamicFilterValidationResponseV3, FilterRequestV1,
    FilterValueError, FilterValuesInputV1, MAX_FILTER_VALUES_PER_FIELD, NormalizedFilterValuesV1,
    TermCampusKey, TermId,
};

use super::query::{checking_term, refuse, respond};
use crate::cli::args::usage;
use crate::cli::output::{CliError, CliErrorCode, Payload, Response};
use crate::cli::project;
use crate::cli::{Invocation, Progress};

#[derive(Clone, Copy)]
enum Dictionary {
    Subjects,
    CoreCodes,
}

pub(super) fn subjects(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    list(invocation, progress, Dictionary::Subjects)
}

pub(super) fn core_codes(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    list(invocation, progress, Dictionary::CoreCodes)
}

/// The check of term `term` on `campuses` -- every campus the instance
/// offers for the term when there are none -- that a search would make, with
/// no other filter.
pub(super) fn scope_request(
    term: TermId,
    campuses: &[CampusCode],
) -> Result<DynamicFilterValidationRequestV3, CliError> {
    let mut input = FilterValuesInputV1::for_term(term);
    input.campuses = campuses.to_vec();
    NormalizedFilterValuesV1::try_new(input)
        .map(|values| DynamicFilterValidationRequestV3::new(FilterRequestV1::new(values)))
        .map_err(|error| match error {
            FilterValueError::TooManyFieldValues => usage(
                "--campus",
                format!(
                    "--campus may be given at most {MAX_FILTER_VALUES_PER_FIELD} different values"
                ),
            ),
            other => CliError::cli(
                CliErrorCode::UsageError,
                format!("the term and campuses are not accepted: {other}"),
            ),
        })
}

fn list(
    invocation: &Invocation<'_>,
    progress: &mut Progress<'_>,
    dictionary: Dictionary,
) -> Response {
    let args = &invocation.args;
    let term = args.term("--term");
    let campuses = args.campuses("--campus");
    if let Err(error) = scope_request(checking_term(&term), &campuses) {
        return refuse(args, error);
    }
    let text = args.text("--query");
    // The table bounds --limit to 1..1000, which every usize holds.
    let limit = usize::try_from(args.integer("--limit")).unwrap_or(usize::MAX);
    respond(invocation, progress, |query, progress| {
        let term = query.term(&term, progress)?;
        let checked: DynamicFilterValidationResponseV3 = query.post(
            PRODUCT_DYNAMIC_FILTER_VALIDATION_PATH,
            &scope_request(term.clone(), &campuses)?,
            &term,
            progress,
        )?;
        let targets: Vec<TermCampusKey> = checked
            .target_versions
            .into_iter()
            .map(|version| version.target)
            .collect();
        let discovery: CatalogDiscoveryResponseV1 = query.post(
            PRODUCT_CATALOG_DISCOVERY_PATH,
            &CatalogDiscoveryRequestV1::new(),
            &term,
            progress,
        )?;
        query.evaluate();
        Ok(match dictionary {
            Dictionary::Subjects => Payload::list(project::subjects(
                &discovery,
                &term,
                &targets,
                text.as_deref(),
                limit,
            )),
            Dictionary::CoreCodes => Payload::list(project::core_codes(
                &discovery,
                &term,
                &targets,
                text.as_deref(),
                limit,
            )),
        })
    })
}
