use crate::api::realtime_secret_routes::mount;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    // the six client-secret and transcription-session paths are mounted from their own module
    mount(state)
}
