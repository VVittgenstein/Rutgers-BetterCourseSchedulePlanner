//! `filters options FIELD`.

use bcsp_application::PRODUCT_FILTER_OPTIONS_PATH;
use bcsp_contracts::{
    FilterOptionsFieldV2, FilterOptionsRequestError, FilterOptionsRequestV2,
    FilterOptionsResponseV2, QUERY_CONTRACT_VERSION, TermId,
};

use super::query::{checking_term, full_view, refuse, respond};
use crate::cli::args::{ParsedArgs, Value, usage};
use crate::cli::output::{CliError, CliErrorCode, Payload, Response};
use crate::cli::project;
use crate::cli::{Invocation, Progress};

/// The request for the values of FIELD in `term`, checked by the contract's
/// own validation, which also puts the campuses in order.
pub(super) fn options_request(
    args: &ParsedArgs,
    term: TermId,
) -> Result<FilterOptionsRequestV2, CliError> {
    let field = match args.positional_values().first() {
        Some(Value::Enum("keyword")) => FilterOptionsFieldV2::Keyword,
        Some(Value::Enum("course-number-band")) => FilterOptionsFieldV2::CourseNumberBand,
        Some(Value::Enum("course-level")) => FilterOptionsFieldV2::CourseLevel,
        Some(Value::Enum("instructor")) => FilterOptionsFieldV2::Instructor,
        Some(Value::Enum("meeting-location")) => FilterOptionsFieldV2::MeetingLocation,
        Some(Value::Enum("exam-code")) => FilterOptionsFieldV2::ExamCode,
        other => panic!("FIELD is not a filter options field: {other:?}"),
    };
    let limit = args.integer("--limit");
    let mut request = FilterOptionsRequestV2 {
        contract_version: QUERY_CONTRACT_VERSION,
        term,
        campuses: args.campuses("--campus"),
        field,
        query: args.text("--query"),
        limit: Some(
            u16::try_from(limit)
                .map_err(|_| usage("--limit", format!("--limit {limit} is too large")))?,
        ),
    };
    request.validate().map_err(|error| match error {
        FilterOptionsRequestError::EmptyCampusSet => {
            usage("--campus", "filters options needs at least one --campus")
        }
        FilterOptionsRequestError::InvalidLimit => {
            usage("--limit", format!("--limit is not accepted: {error}"))
        }
        FilterOptionsRequestError::InvalidQuery => usage(
            "--query",
            "--query is accepted for keyword and instructor only, as text of at most 256 bytes",
        ),
        FilterOptionsRequestError::UnsupportedContractVersion => CliError::cli(
            CliErrorCode::Internal,
            format!("the request could not be built: {error}"),
        ),
    })?;
    Ok(request)
}

pub(super) fn options(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let args = &invocation.args;
    let term = args.term("--term");
    if let Err(error) = options_request(args, checking_term(&term)) {
        return refuse(args, error);
    }
    let full = full_view(args);
    respond(invocation, progress, |query, progress| {
        let term = query.term(&term, progress)?;
        let request = options_request(args, term.clone())?;
        let response: FilterOptionsResponseV2 =
            query.post(PRODUCT_FILTER_OPTIONS_PATH, &request, &term, progress)?;
        query.evaluate();
        Ok(if full {
            Payload::plain(response)
        } else {
            Payload::list(project::filter_options(&response))
        })
    })
}
