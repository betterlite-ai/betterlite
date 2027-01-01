#![cfg(test)]

mod deps;
mod registration;
mod sockets;

use crate::passthrough::route_registration::{
    PassThroughEndpoint, initialize_pass_through_endpoints,
};
use crate::state::ServerState;

async fn install(state: &ServerState, endpoint_json: &str) {
    let endpoint: PassThroughEndpoint = serde_json::from_str(endpoint_json).unwrap();
    let shared = &state.shared;
    initialize_pass_through_endpoints(
        &shared.config_sync.pass_through.routes,
        &[endpoint],
        None,
        &shared.secrets,
        &shared.environment,
    )
    .await
    .unwrap();
}
