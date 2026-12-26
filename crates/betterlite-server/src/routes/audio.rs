use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::middleware::map_response;

use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::production::provider_error::nullable_type;
use crate::api::audio_routes::{AudioState, router};
use crate::api::request_setup::ServerPreparation;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

// B083 owns the four speech and transcription aliases; the route table lives with the audio API
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    router(AudioState {
        config: Arc::new(state.config.clone()),
        user_model: state.shared.cli.user_model.clone(),
        calls: Arc::new(ProductionCalls {
            executor: Arc::clone(state),
            vertex_mint: vertex_credential_cache(state),
            cache: Arc::default(),
        }),
        preparation: Arc::new(ServerPreparation {
            server: Arc::clone(state),
        }),
        hooks: Arc::new(HandlerHooks {
            logging: Arc::clone(&state.shared.proxy_logging),
            tasks: state.shared.http.tracker.clone(),
        }),
        upload_closes: Arc::new(AtomicUsize::new(0)),
    })
    .layer(map_response(nullable_type))
}
