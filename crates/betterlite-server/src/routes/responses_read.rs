use std::sync::Arc;

use axum::Router;

use crate::api::responses_read_routes::{handler, state::ResponsesReadState};
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let route_state = Arc::new(ResponsesReadState::from_server(state));
    handler::router(route_state)
}
