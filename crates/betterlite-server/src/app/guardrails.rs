pub mod policy_api;
pub mod policy_mount;
pub mod policy_tools;
pub mod routes;
pub mod submit_mount;
pub mod usage;

use std::sync::Arc;

use axum::Router;

use self::routes::GuardrailRouteState;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let route_state = GuardrailRouteState::new(state);
    let admin = routes::mount_admin(router, state, &route_state);
    let submissions = submit_mount::mount(admin, state, &route_state);
    let policies = policy_mount::mount(submissions, state, &route_state);
    let tools = policy_tools::mount(policies, state, &route_state);
    let usage = usage::mount(tools, state, &route_state);
    policy_api::mount(usage, state, &route_state)
}

#[cfg_attr(test, mutants::skip)]
pub fn mount_public(router: Router, _state: &Arc<ServerState>) -> Router {
    // the area owner adds its public routes
    router.merge(Router::new())
}

#[cfg_attr(test, mutants::skip)]
pub async fn start(state: &Arc<ServerState>) {
    // Only the policy tools have startup work in this area.
    policy_tools::start(state).await;
}
