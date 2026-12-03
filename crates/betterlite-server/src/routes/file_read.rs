use axum::Router;
use std::sync::Arc;

use crate::api::file_read_route::{production, routes as file_read_routes};
use crate::state::ServerState;
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    match production::state(&state.config, &state.shared) {
        production_state => file_read_routes(Arc::new(production_state)),
    }
}
