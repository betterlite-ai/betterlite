use crate::api::image_routes;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

// the six image paths are registered once, by the api module that owns their handlers
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    image_routes::routes(state)
}
