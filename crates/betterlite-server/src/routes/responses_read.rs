use std::sync::Arc;

use axum::{Router, extract::DefaultBodyLimit};

use crate::api::responses_read_routes::{handler, state::ResponsesReadState};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::route_pre_call::MessagesStep;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let mut read = ResponsesReadState::from_server(state);
    read.pre_call = Arc::new(MessagesStep(pre_call_step(state)));
    handler::router(Arc::new(read)).layer(DefaultBodyLimit::disable())
}
