use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::middleware::map_response;

use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::production::provider_error::nullable_type;
use crate::api::audio_routes::{AudioState, router};
use crate::state::ServerState;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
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
use betterlite_vertex::credential_sources::files::StdFiles;
use betterlite_vertex::credential_sources::handles::{LoadDeps, load_auth};
use betterlite_vertex::credential_sources::sdk::{GoogleAuth, HttpPolicy, SystemClock};
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_interactions::mint::{MintAccessToken, MintFuture};

// B083 owns the four speech and transcription aliases; the route table lives with the audio API
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    router(AudioState {
        config: Arc::new(state.config.clone()),
        user_model: None,
        calls: Arc::new(ProductionCalls {
            executor: Arc::clone(state),
        }),
        hooks: None,
        upload_closes: Arc::new(AtomicUsize::new(0)),
    })
    .layer(map_response(nullable_type))
}

impl MintAccessToken for ServerState {
    fn mint<'mint>(
        &'mint self,
        credentials: Option<&'mint ConfiguredCredentials>,
        project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        Box::pin(async move {
            let google = GoogleAuth {
                client: self.executor.client.clone(),
                policy: HttpPolicy::default(),
            };
            let deps = LoadDeps {
                environment: &self.config.sections.vertex_credential_sources.adc,
                files: &StdFiles,
                http: &google,
                aws: Arc::new(self.shared.aws_credentials.clone()),
                clock: Arc::new(SystemClock),
            };
            let loaded = load_auth(credentials, project, &deps)
                .await
                .map_err(CredentialCacheError::Load)?;
            let token = loaded
                .handle
                .access_token()
                .await
                .map_err(CredentialCacheError::Load)?;
            Ok(AccessToken {
                token,
                project: loaded.project,
            })
        })
    }
}

impl ServerState {
    fn vertex_audio(&self, deployment: &ChatDeployment) -> Audio<'_, ProxiedClient> {
        Audio::bind(
            deployment,
            &self.config.sections.vertex_credential_sources,
            &self.executor.client,
            &self.executor.bundled_catalog,
            self,
        )
    }
    pub(crate) async fn vertex_speech(
        &self,
        deployment: &ChatDeployment,
        request: SpeechRequest<'_>,
        log: &mut LogContext<'_, '_>,
    ) -> Result<SpeechResponse, Box<ProxyException>> {
        let voice = SpeechVoice::Name(request.voice.to_owned());
        self.vertex_audio(deployment)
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
    ) -> Result<TranscriptionAnswer, Box<ProxyException>> {
        self.vertex_audio(deployment)
            .transcribe(model, data, upload, deployment.timeout)
            .await
            .map_err(AudioError::exception)
    }
}
