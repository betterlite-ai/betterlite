use std::sync::Arc;

use axum::{Router, extract::DefaultBodyLimit};

use crate::api::responses_read_routes::{handler, state::ResponsesReadState};
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    handler::router(Arc::new(ResponsesReadState::from_server(state)))
        .layer(DefaultBodyLimit::disable())
}
