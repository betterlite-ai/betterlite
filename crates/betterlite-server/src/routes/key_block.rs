mod deps;
mod failure;
mod handlers;
mod health;
mod record;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;

use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let Some(built) = deps::build(state) else {
        return Router::new();
    };
    handlers::mount(built)
}
