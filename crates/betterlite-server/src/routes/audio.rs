use crate::api::audio_routes;
use crate::state::ServerState;
use axum::Router;
use std::sync::Arc;

// B083 owns the four speech and transcription aliases; the route body lives with the audio API
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    audio_routes::routes(state)
}
