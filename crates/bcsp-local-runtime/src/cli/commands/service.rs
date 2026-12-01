//! `service status`.

use super::query::{full_view, respond};
use crate::cli::output::{Payload, Response};
use crate::cli::project;
use crate::cli::{Invocation, Progress};

pub(super) fn status(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let full = full_view(&invocation.args);
    respond(invocation, progress, |query, progress| {
        let status = query.service_status(progress)?;
        query.evaluate();
        Ok(if full {
            Payload::plain(status)
        } else {
            Payload::plain(project::service(&status))
        })
    })
}
