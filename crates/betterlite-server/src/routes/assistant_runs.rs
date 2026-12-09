use std::sync::Arc;

use axum::Router;

use crate::api::assistant_runs::handler::routes_with;
use crate::api::assistant_runs::state::RunRouteState;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let run = RunRouteState::production(state);
    let shared = Arc::new(run);
    routes_with(shared)
}
