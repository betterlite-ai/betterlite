use std::sync::Arc;

use axum::Router;

use crate::routes::key_regenerate::wiring::job_tasks;
use crate::state::ServerState;

pub(in crate::routes) mod deps;
mod failure;
pub(in crate::routes) mod http;
mod session_cleanup;
mod tests;

// The route and the expired UI session cleanup share one KeyDeleteState, so both delete through the same ports and events.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let deps = deps::build(state);
    let (tasks, shutdown) = job_tasks(state);
    session_cleanup::install(state, &deps, &tasks, &shutdown);
    http::mount(deps)
}
