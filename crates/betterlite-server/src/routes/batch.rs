use crate::api::{batch_read_routes, batch_routes};
use crate::state::ServerState;
use axum::Router;
use axum::routing::post;
use std::sync::Arc;

// cancel's POST joins retrieve's GET on the same catch-all paths; create, retrieve and list mount from their own stubs
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let route_state = Arc::new(batch_routes::BatchCancelRouteState::new(state));
    Router::new()
        .route(batch_read_routes::BATCHES_PATH, post(batch_routes::cancel))
        .route(
            batch_read_routes::V1_BATCHES_PATH,
            post(batch_routes::cancel),
        )
        .route(
            batch_read_routes::PROVIDER_BATCHES_PATH,
            post(batch_routes::cancel),
        )
        .with_state(route_state)
}
