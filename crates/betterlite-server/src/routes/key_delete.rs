use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;

mod deps;
mod failure;
mod http;
mod tests;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    http::mount(deps::build(state))
}
