use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::middleware::map_response;

use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::production::provider_error::nullable_type;
use crate::api::audio_routes::{AudioState, router};
use crate::state::ServerState;

use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_core::api::vertex_media_bindings::SpeechInput;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_provider::vertex_media_dispatch::audio::{Audio, AudioError};
use betterlite_vertex::vertex_interactions::mint::MintAccessToken;

use crate::server::chat_setup::vertex_embedding::credential_cache::vertex_credential_cache;

// B083 owns the four speech and transcription aliases; the route table lives with the audio API
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    router(AudioState {
        config: Arc::new(state.config.clone()),
        user_model: None,
        calls: Arc::new(ProductionCalls {
            executor: Arc::clone(state),
            vertex_mint: Some(vertex_credential_cache(state)),
        }),
        hooks: None,
        upload_closes: Arc::new(AtomicUsize::new(0)),
    })
    .layer(map_response(nullable_type))
}

impl ServerState {
    fn vertex_audio<'call>(
        &'call self,
        deployment: &'call ChatDeployment,
        mint: &'call dyn MintAccessToken,
    ) -> Audio<'call, ProxiedClient> {
        Audio::bind(
            deployment,
            &self.config.sections.vertex_credential_sources,
            &self.executor.client,
            &self.executor.bundled_catalog,
            mint,
        )
    }
    pub(crate) async fn vertex_speech(
        &self,
        deployment: &ChatDeployment,
        request: SpeechRequest<'_>,
        log: &mut LogContext<'_, '_>,
        mint: &dyn MintAccessToken,
    ) -> Result<SpeechResponse, Box<ProxyException>> {
        let voice = SpeechVoice::Name(request.voice.to_owned());
        self.vertex_audio(deployment, mint)
            .speech(
                SpeechInput {
                    model: request.model,
                    input: request.input,
                    voice: Some(&voice),
                    options: request.options,
                    api_key: deployment.api_key.as_ref(),
                    client: None,
                    aspeech: true,
                    timeout: deployment.timeout,
                },
                log,
            )
            .await
            .map_err(AudioError::exception)
    }
    pub(crate) async fn vertex_transcribe(
        &self,
        deployment: &ChatDeployment,
        model: &str,
        data: &JsonObject,
        upload: &ProcessedAudioFile,
        mint: &dyn MintAccessToken,
    ) -> Result<TranscriptionAnswer, Box<ProxyException>> {
        transcribe_vertex_audio(self, deployment, model, data, upload, mint).await
    }
}

async fn transcribe_vertex_audio(
    server: &ServerState,
    deployment: &ChatDeployment,
    model: &str,
    data: &JsonObject,
    upload: &ProcessedAudioFile,
    mint: &dyn MintAccessToken,
) -> Result<TranscriptionAnswer, Box<ProxyException>> {
    server
        .vertex_audio(deployment, mint)
        .transcribe(model, data, upload, deployment.timeout)
        .await
        .map_err(AudioError::exception)
}
