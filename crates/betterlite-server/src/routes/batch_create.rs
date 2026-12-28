use crate::api::{batch_create_route, batch_list_route};
use crate::state::ServerState;
use axum::Router;
use axum::routing::post;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let route_state = Arc::new(batch_create_route::BatchCreateRouteState::new(state));
    Router::new()
        .route(
            batch_list_route::BATCHES_PATH,
            post(batch_create_route::create),
        )
        .route(
            batch_list_route::V1_BATCHES_PATH,
            post(batch_create_route::create),
        )
        .route(
            batch_list_route::PROVIDER_BATCHES_PATH,
            post(batch_create_route::create),
        )
        .with_state(route_state)
}
