use std::sync::Arc;

use axum::Router;

use crate::api::assistant_thread_routes;
use crate::api::assistant_thread_routes::state::ThreadRouteState;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let route_state = Arc::new(ThreadRouteState::production(state));
    assistant_thread_routes::router_with(route_state)
}
