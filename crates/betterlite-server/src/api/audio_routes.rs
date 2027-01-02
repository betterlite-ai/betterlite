use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::post;
use betterlite_config::types::Config;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use crate::api::request_setup::RoutePreparation;
pub(crate) mod calls;
mod headers;
pub(crate) mod production;
mod render;
mod routing;
pub(crate) mod speech;
mod steps;
pub(crate) mod tests;
mod transcription;
mod transcription_form;
pub(crate) mod upload;
#[derive(Clone)]
pub(crate) struct AudioState {
    pub(crate) config: Arc<Config>,
    pub(crate) user_model: Option<String>,
    pub(crate) calls: Arc<dyn calls::AudioCalls>,
    pub(crate) preparation: Arc<dyn RoutePreparation>,
    pub(crate) hooks: Arc<dyn calls::AudioHooks>,
    pub(crate) upload_closes: Arc<AtomicUsize>,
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
