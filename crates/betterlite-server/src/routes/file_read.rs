use std::sync::Arc;

use axum::Router;

use crate::api::file_read_route as file_read_route_api;
use crate::api::file_read_route::production as file_read_route_production;
use crate::state::ServerState;
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    file_read_route_api::routes(
        Some(Arc::new(file_read_route_production::state(
            &state.config,
            &state.shared,
            Arc::clone(&state.redactor),
        ))),
        super::file_content::state(state),
    )
}
