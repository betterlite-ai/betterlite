use crate::state::ServerState;
use axum::Router;
use axum::routing::post;
use std::sync::Arc;

use self::wiring::UpdateState;

mod checks;
mod context;
mod effects;
mod grants;
mod http;
mod support;
mod wiring;

mod tests;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(http::UPDATE_PATH, post(http::update))
        .with_state(Arc::new(UpdateState::build(state)))
}
