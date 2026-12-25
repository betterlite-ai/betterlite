pub mod config_writer;
pub mod embedder;
pub mod kill_switch_client;
pub mod public_groups;
pub mod settings;
pub mod stores;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_server_mcp::agent_endpoints::agent_reads::features::StoreAgentFeatureGate;
use betterlite_server_mcp::agent_endpoints::agent_reads::postgres::PgAgentReads;
use betterlite_server_mcp::agent_endpoints::agent_writes::state::AgentWriteState;
use betterlite_server_mcp::agent_endpoints::agent_writes::{agent_write_routes, proxy_urls};
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::agent_identity_routes;

use self::settings::{identity_settings, jwt_agent_settings};
use self::stores::{StoreIdentityStatus, privileges, write_store};
use crate::app::agents::services::AgentServices;
use crate::state::ServerState;

// The identity and write routes; the admin action routes need the live config B10314 shares, the read routes B4780's resolver over B8621's human sources
#[must_use]
pub fn routes(state: &ServerState, services: &AgentServices) -> Router {
    let identity = identity_settings(&state.config);
    let status = StoreIdentityStatus {
        store: services.store.clone(),
    };
    let features = StoreAgentFeatureGate {
        settings: state.config.sections.management_rbac,
        privileges: Arc::new(privileges(state, services)),
    };
    let writes = AgentWriteState {
        store: Arc::new(write_store(&state.shared)),
        reads: Arc::new(PgAgentReads {
            store: state.shared.db.clone(),
        }),
        urls: Arc::new(proxy_urls(&state.config)),
        registry: Arc::clone(&services.agents.registry),
        features: Arc::new(features),
        identity: identity.clone(),
        jwt: jwt_agent_settings(&state.config),
        masker: Arc::new(SensitiveDataMasker::default()),
    };
    agent_identity_routes(identity, status).merge(agent_write_routes(writes))
}
