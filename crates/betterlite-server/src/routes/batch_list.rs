use crate::api::batch_list_route;
use crate::state::ServerState;
use axum::Router;
use axum::routing::get;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let route_state = Arc::new(batch_list_route::BatchListRouteState::new(state));
    Router::new()
        .route(batch_list_route::BATCHES_PATH, get(batch_list_route::list))
        .route(
            batch_list_route::V1_BATCHES_PATH,
            get(batch_list_route::list),
        )
        .route(
            batch_list_route::PROVIDER_BATCHES_PATH,
            get(batch_list_route::list),
        )
        .with_state(route_state)
}
