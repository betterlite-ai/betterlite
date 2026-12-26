use crate::api::realtime_websocket_route::mount;
use crate::app::inference::pre_call::pre_call_step;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let server = Arc::clone(state);
    let pre_call = pre_call_step(state);
    mount(server, pre_call)
}
