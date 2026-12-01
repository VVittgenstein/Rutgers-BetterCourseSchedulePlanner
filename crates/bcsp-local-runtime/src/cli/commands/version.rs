//! `version`: the release and the contract versions the output depends on.

use bcsp_contracts::{
    API_PROTOCOL_VERSION, CATALOG_CONTRACT_VERSION, OPEN_CONTRACT_VERSION, QUERY_CONTRACT_VERSION,
    SERVICE_STATUS_V2_CONTRACT_VERSION, WATCH_CONTRACT_VERSION,
};
use serde::Serialize;

use crate::cli::output::{CLI_CONTRACT, Payload, RELEASE, Response};
use crate::{LOCAL_DESIRED_WATCH_CONTRACT_VERSION, LOCAL_INSTANCE_CONTRACT_VERSION};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VersionReport {
    release: &'static str,
    cli_contract: u32,
    contracts: Contracts,
}

/// The version of every contract a command decodes or projects.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Contracts {
    api_protocol: u16,
    query: u16,
    open: u16,
    catalog: u16,
    service_status: u16,
    watch: u16,
    desired_watch: u32,
    local_instance: u16,
}

pub(super) fn run() -> Response {
    Response::success(Payload::plain(VersionReport {
        release: RELEASE,
        cli_contract: CLI_CONTRACT,
        contracts: Contracts {
            api_protocol: API_PROTOCOL_VERSION.as_u16(),
            query: QUERY_CONTRACT_VERSION.as_u16(),
            open: OPEN_CONTRACT_VERSION.as_u16(),
            catalog: CATALOG_CONTRACT_VERSION.as_u16(),
            service_status: SERVICE_STATUS_V2_CONTRACT_VERSION,
            watch: WATCH_CONTRACT_VERSION.as_u16(),
            desired_watch: LOCAL_DESIRED_WATCH_CONTRACT_VERSION,
            local_instance: LOCAL_INSTANCE_CONTRACT_VERSION,
        },
    }))
}
