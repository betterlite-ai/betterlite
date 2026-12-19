use crate::api::messages_token_route::mount;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    // the three Messages token routes are mounted from their own module
    mount(state)
}
