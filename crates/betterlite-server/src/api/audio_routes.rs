use crate::state::ServerState;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::post;
use betterlite_config::types::Config;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
mod calls;
mod headers;
mod production;
mod render;
mod speech;
mod tests;
mod transcription;
mod transcription_form;
mod upload;
#[derive(Clone)]
pub(crate) struct AudioState {
    pub(crate) config: Arc<Config>,
    pub(crate) user_model: Option<String>,
    pub(crate) calls: Arc<dyn calls::AudioCalls>,
    pub(crate) hooks: Option<Arc<dyn calls::AudioHooks>>,
    pub(crate) upload_closes: Arc<AtomicUsize>,
}
impl AudioState {
    fn production(state: &Arc<ServerState>) -> Self {
        Self {
            config: Arc::new(state.config.clone()),
            user_model: None,
            calls: Arc::new(production::ProductionCalls {
                executor: Arc::clone(&state.executor),
            }),
            hooks: None,
            upload_closes: Arc::new(AtomicUsize::new(0)),
        }
    }
}
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    router(AudioState::production(state))
}
pub(crate) fn router(state: AudioState) -> Router {
    Router::new()
        .route("/audio/speech", post(speech::speech))
        .route("/v1/audio/speech", post(speech::speech))
        .route("/audio/transcriptions", post(transcription::transcription))
        .route(
            "/v1/audio/transcriptions",
            post(transcription::transcription),
        )
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}
