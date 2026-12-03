use axum::Router;
use std::sync::Arc;

use crate::state::ServerState;
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    crate::api::file_read_route::routes(Arc::new(crate::api::file_read_route::production::state(
        &state.config,
        &state.shared,
    )))
}
