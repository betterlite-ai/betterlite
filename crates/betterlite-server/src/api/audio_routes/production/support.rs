use std::collections::{BTreeMap, BTreeSet};

use betterlite_core::api::vertex_media_bindings::SpeechInput;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::speech::call::{SpeechCall, audio_speech};
use betterlite_openai::speech::client::SpeechConnection;
use betterlite_openai::speech::error::SpeechError;
use betterlite_openai::speech::logging::{SpeechLogRecord, SpeechLogger};
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_openai::transcription::call::TranscriptionRequest;
use betterlite_openai::transcription::client::TranscriptionConnection;
use betterlite_openai::transcription::config::{TranscriptionFamily, map_openai_params};
use betterlite_provider::api::rerank_operations::logging;
use betterlite_provider::vertex_media_dispatch::audio::{
    Audio as VertexAudio, AudioError as VertexAudioError,
};
use betterlite_vertex::token_cache::CredentialCache;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::api::audio_routes::calls::{
    AudioFailure, ServedSpeech, SpeechCallInput, TranscriptionCallInput, generic_failure,
};
use crate::state::ServerState;

pub(super) fn transcription_connection(deployment: &ChatDeployment) -> TranscriptionConnection {
    TranscriptionConnection {
        api_key: deployment.api_key.clone(),
        environment_api_key: None,
        api_base: Some(deployment.api_base.clone()).filter(|base| !base.is_empty()),
        timeout: deployment.timeout,
        max_retries: super::OPENAI_MAX_RETRIES,
        shared_session: None,
    }
}

pub(super) fn transcription_request<'model>(
    model: &'model str,
    call: &TranscriptionCallInput<'_>,
) -> TranscriptionRequest<'model> {
    let family = if model.contains("gpt-4o") {
        TranscriptionFamily::Gpt
    } else {
        TranscriptionFamily::Whisper
    };
    let mut params = call.data.clone();
    params.shift_remove("model");
    TranscriptionRequest {
        model,
        family: Some(family),
        optional_params: map_openai_params(family, &params),
        atranscription: true,
    }
}

pub(super) struct Routing {
    pub(super) environment: BTreeMap<String, String>,
    names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    globals: GlobalCredentials,
}

impl Routing {
    pub(super) fn new(state: &ServerState) -> Self {
        let resolved_environment = environment(state);
        let names = state
            .config
            .model_list
            .iter()
            .map(|deployment| deployment.model_name.clone())
            .collect();
        let custom_providers = BTreeSet::new();
        let registry = JSONProviderRegistry::load();
        let globals = GlobalCredentials::from(&state.config);
        Self {
            environment: resolved_environment,
            names,
            custom_providers,
            registry,
            globals,
        }
    }
    pub(super) fn context<'state>(
        &'state self,
        state: &'state ServerState,
    ) -> ResolutionContext<'state> {
        ResolutionContext {
            catalog: state.shared.bundled_catalog.as_ref(),
            known_model_names: &self.names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: self.globals.clone(),
        }
    }
}

fn environment(state: &ServerState) -> BTreeMap<String, String> {
    let mut environment = state.shared.environment.clone();
    for (name, value) in &state.config.environment_variables {
        match value {
            Some(secret) => {
                environment.insert(name.clone(), secret.expose_secret().to_owned());
            }
            None => {
                environment.remove(name);
            }
        }
    }
    environment
}

pub(super) fn call_logging(
    state: &ServerState,
    call_type: &str,
    model: &str,
) -> Result<LoggingState, LoggingStateError> {
    logging::logging_state(
        &state.executor.redactor,
        call_type,
        model,
        "",
        &IndexMap::new(),
    )
}

pub(super) fn pre_post_env(state: &ServerState) -> PrePostEnv<'_> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &state.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    }
}

pub(super) fn has_slug(model: &str, slugs: &[&str]) -> bool {
    model
        .split('/')
        .next()
        .is_some_and(|slug| slugs.contains(&slug))
}

pub(super) async fn run_speech(
    request: SpeechRequest<'_>,
    connection: SpeechConnection,
    executor: &ChatExecutor,
) -> Result<SpeechResponse, SpeechError> {
    let mut logger = SilentSpeechLogger;
    let future = audio_speech(
        SpeechCall {
            request,
            connection,
            aspeech: true,
        },
        &mut logger,
        &executor.client,
    )?;
    future.await
}

struct SilentSpeechLogger;

impl SpeechLogger for SilentSpeechLogger {
    fn pre_call(&mut self, _record: SpeechLogRecord<'_>) -> Result<(), PrePostError> {
        Ok(())
    }
}

// OpenAI and Studio need only the executor. Other providers use the server's shared services.
pub(super) trait AudioContext: Send + Sync {
    fn resources(&self) -> (&ChatExecutor, Option<&ServerState>);
}

impl AudioContext for ChatExecutor {
    fn resources(&self) -> (&ChatExecutor, Option<&ServerState>) {
        (self, None)
    }
}

impl AudioContext for ServerState {
    fn resources(&self) -> (&ChatExecutor, Option<&ServerState>) {
        (&self.executor, Some(self))
    }
}

pub(super) async fn vertex_speech(
    server: &ServerState,
    deployment: &ChatDeployment,
    model: &str,
    call: SpeechCallInput<'_>,
    mint: &CredentialCache,
) -> Result<ServedSpeech, AudioFailure> {
    let mut logging = call_logging(server, "speech", model).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })?;
    let env = pre_post_env(server);
    let mut log = LogContext {
        state: &mut logging,
        env: &env,
    };
    let voice = SpeechVoice::Name(call.voice.to_owned());
    let input = SpeechInput {
        model,
        input: call.input,
        voice: Some(&voice),
        options: call.options,
        api_key: deployment.api_key.as_ref(),
        client: None,
        aspeech: true,
        timeout: deployment.timeout,
    };
    let response = VertexAudio::bind(
        deployment,
        &server.config.sections.vertex_credential_sources,
        &server.executor.client,
        &server.executor.bundled_catalog,
        mint,
    )
    .speech(input, &mut log)
    .await
    .map_err(|error| AudioFailure::Other(VertexAudioError::exception(error)))?;
    Ok(ServedSpeech {
        content_type: response.content_type,
        body: response.body,
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    })
}
