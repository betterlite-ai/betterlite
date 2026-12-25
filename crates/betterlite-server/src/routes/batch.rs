use crate::api::batch_read_routes::{BATCHES_PATH, PROVIDER_BATCHES_PATH, V1_BATCHES_PATH};
use crate::api::batch_routes::{CancelState, cancel};
use crate::state::ServerState;
use axum::Router;
use axum::routing::post;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    // Axum requires a catch-all to be last, so the handler checks its /cancel suffix.
    let route = Arc::new(CancelState::new(state));
    Router::new()
        .route(BATCHES_PATH, post(cancel))
        .route(V1_BATCHES_PATH, post(cancel))
        .route(PROVIDER_BATCHES_PATH, post(cancel))
        .with_state(route)
}
