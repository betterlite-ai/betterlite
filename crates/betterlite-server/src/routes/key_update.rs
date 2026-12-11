use crate::state::ServerState;
use axum::Router;
use axum::routing::post;
use betterlite_server_management::python_hooks::PythonHooks;
use std::sync::Arc;

use self::wiring::UpdateState;

mod checks;
mod context;
mod effects;
mod events;
mod grants;
mod http;
pub(in crate::routes) mod support;
mod wiring;
mod wrapper;

mod tests;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>, python_hooks: &Arc<PythonHooks>) -> Router {
    Router::new()
        .route(http::UPDATE_PATH, post(http::update))
        .with_state(Arc::new(UpdateState::build(state, python_hooks)))
}
