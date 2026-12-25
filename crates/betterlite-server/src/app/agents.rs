pub mod a2a;
pub mod a2a_backend_auth;
pub mod a2a_ports;
pub mod api;
pub mod auth_ports;
pub mod services;
pub mod skills;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Router;

use self::services::AgentServices;
use crate::public_endpoints::agent_fields::agent_fields_routes;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    // B8645's agent ports are built once here, and every agents route shares them
    let services = AgentServices::new(&state.config, &state.shared);
    router.merge(api::routes(state, &services))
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
