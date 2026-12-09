use std::sync::Arc;

use axum::Router;

use crate::api::assistant_thread_routes;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    assistant_thread_routes::routes(state)
}
