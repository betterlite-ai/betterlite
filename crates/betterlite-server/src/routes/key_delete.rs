use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;

mod deps;
mod failure;
mod http;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    deps::build(state).map_or_else(Router::new, http::mount)
}
