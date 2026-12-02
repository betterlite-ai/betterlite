use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    crate::api::responses_read_routes::routes(state)
}
