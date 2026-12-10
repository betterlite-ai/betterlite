mod deps;
mod failure;
mod handlers;
mod health;
mod record;
mod tests;

use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    handlers::mount(deps::build(state))
}
