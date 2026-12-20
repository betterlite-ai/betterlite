use crate::api::rerank_routes;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    // B8636 fills the router with RouterSingleCalls; until then every call takes the SDK branch
    rerank_routes::routes(state, None)
}
