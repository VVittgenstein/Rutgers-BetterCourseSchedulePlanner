//! `service status`.

use super::query::{discovery_not_ready, full_view, respond};
use crate::cli::output::{Payload, Response};
use crate::cli::project;
use crate::cli::{Invocation, Progress};
use crate::cli::{
    args::Value,
    http::{Request, success_data},
    output::{CliError, CliErrorCode},
};
use bcsp_application::{
    PRODUCT_CATALOG_DISCOVERY_PATH, PRODUCT_SERVICE_STATUS_PATH, is_product_campus,
};
use bcsp_contracts::{
    CatalogDiscoveryAvailability, CatalogDiscoveryRequestV1, CatalogDiscoveryResponseV1,
};

pub(super) fn status(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Response {
    let full = full_view(&invocation.args);
    respond(invocation, progress, |query, progress| {
        let status = if let Some(Value::Term(input)) = invocation.args.last("--term") {
            let term = query.term(&input, progress)?;
            let mut campuses = invocation.args.campuses("--campus");
            if campuses.is_empty() {
                campuses = query.until_ready(progress, |query, progress| {
                    let mut campuses = Vec::new();
                    let global = query.service_status(progress)?;
                    let discovery: CatalogDiscoveryResponseV1 = query.client.post_data(
                        PRODUCT_CATALOG_DISCOVERY_PATH,
                        &CatalogDiscoveryRequestV1::new(),
                        query.policy,
                        progress,
                    )?;
                    campuses.extend(
                        discovery
                            .targets
                            .iter()
                            .filter(|entry| {
                                entry.key.term() == &term
                                    && is_product_campus(entry.key.campus().as_str())
                            })
                            .map(|entry| entry.key.campus().clone()),
                    );
                    campuses.extend(
                        global
                            .targets
                            .iter()
                            .filter(|row| row.target.term() == &term && row.usable)
                            .map(|row| row.target.campus().clone()),
                    );
                    if campuses.is_empty() {
                        if global.discovery.availability
                            == CatalogDiscoveryAvailability::UnavailableNoFirstSuccess
                        {
                            return Ok(super::query::Attempt::NotYet(discovery_not_ready(&global)));
                        }
                        return Err(CliError::cli(
                            CliErrorCode::TermNotOffered,
                            format!("The instance lists no product campus for {term}."),
                        ));
                    }
                    Ok(super::query::Attempt::Ready(campuses))
                })?;
            }
            campuses.sort();
            campuses.dedup();
            let mut path = format!("{PRODUCT_SERVICE_STATUS_PATH}?activeTerm={term}");
            for campus in campuses {
                path.push_str("&activeCampus=");
                path.push_str(campus.as_str());
            }
            let request = Request::scoped_get(path);
            let response = query.client.send(&request, query.policy, progress)?;
            success_data(request.path(), &response)?
        } else {
            query.service_status(progress)?
        };
        query.evaluate();
        Ok(if full {
            Payload::plain(status)
        } else {
            Payload::plain(project::service(&status))
        })
    })
}
