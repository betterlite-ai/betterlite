use crate::api::rerank_routes;
use crate::app::inference::route_ports::router_rerank::rerank_router;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    // load_config builds a Router whatever the model list holds, so the route never takes the no-router branch
    rerank_routes::routes(state, Some(rerank_router(state)))
}
