use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::middleware::map_response;

use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::production::provider_error::nullable_type;
use crate::api::audio_routes::{AudioState, router};
use crate::state::ServerState;

// B083 owns the four speech and transcription aliases; the route table lives with the audio API
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    router(AudioState {
        config: Arc::new(state.config.clone()),
        user_model: None,
        calls: Arc::new(ProductionCalls {
            executor: Arc::clone(&state.executor),
            state: Arc::clone(state),
        }),
        hooks: None,
        upload_closes: Arc::new(AtomicUsize::new(0)),
    })
    .layer(map_response(nullable_type))
}
