//! `sections search` and `sections show`.

use bcsp_application::{PRODUCT_SECTION_DETAIL_PATH, PRODUCT_SECTION_SEARCH_PATH};
use bcsp_contracts::{
    SectionDetailRequestV1, SectionDetailResponseV1, SectionQueryRequestV1, SectionQueryResponseV1,
    TermId,
};

use super::query::{FilterDraft, checking_term, full_view, page, refuse, respond, section_sort};
use crate::cli::args::{ParsedArgs, Value};
use crate::cli::output::{CliError, Payload, Response};
use crate::cli::project::{self, Full};
use crate::cli::{Invocation, Progress};

/// The request `sections search` sends for `term`.
pub(super) fn search_request(
    args: &ParsedArgs,
    draft: &FilterDraft,
    term: TermId,
) -> Result<SectionQueryRequestV1, CliError> {
    Ok(SectionQueryRequestV1 {
        filters: draft.filters(term)?,
        page: page(args)?,
        sort: section_sort(args),
    })
}

pub(super) fn search(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let args = &invocation.args;
    let draft = match FilterDraft::from_args(args) {
        Ok(draft) => draft,
        Err(error) => return refuse(args, error),
    };
    if let Err(error) = search_request(args, &draft, checking_term(draft.term())) {
        return refuse(args, error);
    }
    let full = full_view(args);
    respond(invocation, progress, |query, progress| {
        let term = query.term(draft.term(), progress)?;
        let request = search_request(args, &draft, term.clone())?;
        let response: SectionQueryResponseV1 =
            query.post(PRODUCT_SECTION_SEARCH_PATH, &request, &term, progress)?;
        let at = query.evaluate();
        Ok(if full {
            Payload::list(Full::new(response))
        } else {
            Payload::list(project::sections(&response, at))
        })
    })
}

pub(super) fn show(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let args = &invocation.args;
    let key = match args.positional_values().first() {
        Some(Value::SectionKey(key)) => key.clone(),
        other => panic!("KEY is not a section key: {other:?}"),
    };
    let full = full_view(args);
    respond(invocation, progress, |query, progress| {
        let term = query.term(&key.term, progress)?;
        let request = SectionDetailRequestV1::new(key.key(term.clone()));
        let response: SectionDetailResponseV1 =
            query.post(PRODUCT_SECTION_DETAIL_PATH, &request, &term, progress)?;
        let at = query.evaluate();
        Ok(if full {
            Payload::plain(response)
        } else {
            Payload::plain(project::section_detail(&response, at))
        })
    })
}
