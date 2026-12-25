use std::sync::Arc;

use axum::Router;

use crate::api::realtime_secret_routes::hooks::PassThroughHooks;
use crate::api::realtime_secret_routes::mount_with_hooks;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    // the six client-secret and transcription-session paths are mounted from their own module
    mount_with_hooks(state, Arc::new(PassThroughHooks))
}
