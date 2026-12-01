//! `courses search` and `courses show`.

use bcsp_application::{PRODUCT_COURSE_DETAIL_PATH, PRODUCT_COURSE_SEARCH_PATH};
use bcsp_contracts::{
    CourseDetailRequestV1, CourseDetailResponseV1, CourseQueryRequestV1, CourseQueryResponseV1,
    TermId,
};

use super::query::{FilterDraft, checking_term, course_sort, full_view, page, refuse, respond};
use crate::cli::args::{ParsedArgs, Value};
use crate::cli::output::{CliError, Payload, Response};
use crate::cli::project::{self, Full};
use crate::cli::{Invocation, Progress};

/// The request `courses search` sends for `term`.
pub(super) fn search_request(
    args: &ParsedArgs,
    draft: &FilterDraft,
    term: TermId,
) -> Result<CourseQueryRequestV1, CliError> {
    Ok(CourseQueryRequestV1 {
        filters: draft.filters(term)?,
        page: page(args)?,
        sort: course_sort(args),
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
    let sample = usize::try_from(args.integer("--sections-per-course")).unwrap_or(usize::MAX);
    let full = full_view(args);
    respond(invocation, progress, |query, progress| {
        let term = query.term(draft.term(), progress)?;
        let request = search_request(args, &draft, term.clone())?;
        let response: CourseQueryResponseV1 =
            query.post(PRODUCT_COURSE_SEARCH_PATH, &request, &term, progress)?;
        let at = query.evaluate();
        Ok(if full {
            Payload::list(Full::new(response))
        } else {
            Payload::list(project::courses(&response, sample, at))
        })
    })
}

pub(super) fn show(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let args = &invocation.args;
    let key = match args.positional_values().first() {
        Some(Value::CourseKey(key)) => key.clone(),
        other => panic!("KEY is not a course key: {other:?}"),
    };
    let full = full_view(args);
    respond(invocation, progress, |query, progress| {
        let term = query.term(&key.term, progress)?;
        let request = CourseDetailRequestV1::new(key.key(term.clone()));
        let response: CourseDetailResponseV1 =
            query.post(PRODUCT_COURSE_DETAIL_PATH, &request, &term, progress)?;
        let at = query.evaluate();
        Ok(if full {
            Payload::plain(response)
        } else {
            Payload::plain(project::course_detail(&response, at))
        })
    })
}
