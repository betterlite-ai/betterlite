use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::middleware::map_response;

use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::production::provider_error::nullable_type;
use crate::api::audio_routes::{AudioState, router};
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_core::api::vertex_media_bindings::SpeechInput;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_provider::vertex_media_dispatch::audio::{Audio, AudioError};
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_interactions::mint::MintAccessToken;

use crate::api::audio_routes::calls::{AudioFailure, TranscriptionCallInput};

mod vertex {
    use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
    use betterlite_error::proxy_exception::ProxyException;
    use betterlite_logging::logging_pre_post::context::LogContext;
    use betterlite_logging::logging_pre_post::env::{
        DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
    };
    use betterlite_logging::logging_privacy::request::Decision;
    use betterlite_openai::chat::deployment::ChatDeployment;
    use betterlite_openai::speech::request::SpeechRequest;
    use betterlite_openai::speech::result::SpeechResponse;
    use betterlite_provider::api::rerank_operations::logging;
    use betterlite_provider::vertex_media_dispatch::audio::AudioError;
    use betterlite_vertex::token_cache::CredentialCache;
    use chrono::Utc;
    use indexmap::IndexMap;

    use crate::api::audio_routes::calls::{AudioFailure, TranscriptionCallInput, generic_failure};
    use crate::state::ServerState;

    pub(super) async fn speech(
        server: &ServerState,
        deployment: &ChatDeployment,
        request: SpeechRequest<'_>,
        mint: &CredentialCache,
    ) -> Result<SpeechResponse, AudioFailure> {
        let mut logging = logging::logging_state(
            &server.executor.redactor,
            "speech",
            request.model,
            "",
            &IndexMap::new(),
        )
        .map_err(|error| {
            AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
        })?;
        let mut log = LogContext {
            state: &mut logging,
            env: &pre_post_env(server),
        };
        server
            .vertex_speech(deployment, request, &mut log, mint)
            .await
            .map_err(AudioFailure::Other)
    }

    pub(super) async fn transcribe(
        server: &ServerState,
        deployment: &ChatDeployment,
        model: &str,
        call: TranscriptionCallInput<'_>,
        mint: &CredentialCache,
    ) -> Result<TranscriptionAnswer, Box<ProxyException>> {
        server
            .vertex_audio(deployment, mint)
            .transcribe(model, call.data, call.upload, deployment.timeout)
            .await
            .map_err(AudioError::exception)
    }

    fn pre_post_env(server: &ServerState) -> PrePostEnv<'_> {
        PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &server.executor.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: Utc::now().fixed_offset(),
        }
    }
}

// B083 owns the four speech and transcription aliases; the route table lives with the audio API
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    router(AudioState {
        config: Arc::new(state.config.clone()),
        user_model: None,
        calls: Arc::new(ProductionCalls {
            executor: Arc::clone(state),
            vertex_mint: vertex_credential_cache(state),
        }),
        hooks: None,
        upload_closes: Arc::new(AtomicUsize::new(0)),
    })
    .layer(map_response(nullable_type))
}

impl ServerState {
    pub(crate) fn vertex_audio<'call>(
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

    pub(crate) async fn vertex_speech_call(
        &self,
        deployment: &ChatDeployment,
        request: SpeechRequest<'_>,
        mint: &CredentialCache,
    ) -> Result<SpeechResponse, AudioFailure> {
        vertex::speech(self, deployment, request, mint).await
    }

    pub(crate) async fn vertex_transcription_call(
        &self,
        deployment: &ChatDeployment,
        model: &str,
        call: TranscriptionCallInput<'_>,
        mint: &CredentialCache,
    ) -> Result<TranscriptionAnswer, Box<ProxyException>> {
        vertex::transcribe(self, deployment, model, call, mint).await
    }
}
