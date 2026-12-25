use crate::api::batch_read_routes;
use crate::state::ServerState;
use axum::Router;
use axum::routing::get;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let route_state = Arc::new(batch_read_routes::BatchReadRouteState::new(state));
    Router::new()
        .route(
            batch_read_routes::BATCHES_PATH,
            get(batch_read_routes::retrieve),
        )
        .route(
            batch_read_routes::V1_BATCHES_PATH,
            get(batch_read_routes::retrieve),
        )
        .route(
            batch_read_routes::PROVIDER_BATCHES_PATH,
            get(batch_read_routes::retrieve),
        )
        .with_state(route_state)
}
