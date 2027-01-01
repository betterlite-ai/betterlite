pub mod a2a;
pub mod a2a_backend_auth;
pub mod a2a_ports;
pub mod api;
pub mod auth_ports;
pub mod services;
pub mod skills;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::middleware::from_fn_with_state;
use axum::{Extension, Router};
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_server_mcp::agent_endpoints::agent_models::AgentModelRows;

use self::api::agent_routes;
use self::api::config_file::mcp::track_publication;
use self::services::ServerAccess;
use crate::public_endpoints::agent_fields::agent_fields_routes;
use crate::routes::with_request_timeout;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    // the process's one set of agent services, which the JWT team checks already read
    let services = &state.jwt_team_authorization.agents;
    let rows = AgentModelRows {
        access: Arc::<ServerAccess>::clone(&services.access),
        registry: Arc::<AgentRegistry>::clone(&services.agents.registry),
    };
    // MCP is already mounted here, including its writer permit and registry update.
    let tracker = state.shared.http.tracker.clone();
    // The model info routes are already mounted, so the extension reaches both.
    let listed = router
        .layer(Extension(rows))
        .layer(from_fn_with_state(tracker, track_publication))
        .merge(a2a::routes(state));
    match agent_routes(state, services) {
        Ok(agents) => listed.merge(with_request_timeout(agents)),
        Err(error) => {
            tracing::error!(%error, "cannot build the agents API");
            listed
        }
    }
}

#[cfg_attr(test, mutants::skip)]
pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    // Discovery clients send no key even when the proxy has a master key.
    let with_skills = skills::mount_public(router, state);
    // LiteLLM serves the create-agent field catalog with no key check, so it stays outside the auth layers
    with_skills.merge(agent_fields_routes())
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}
