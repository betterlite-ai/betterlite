use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    crate::api::messages_token_route::mount(state)
}
