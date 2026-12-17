use std::collections::{BTreeMap, BTreeSet};

use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::speech::request::SpeechRequest;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_provider::api::rerank_operations::logging;
use betterlite_provider::vertex_media_dispatch::audio::AudioError;
use betterlite_vertex::vertex_interactions::mint::MintAccessToken;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use super::super::calls::{AudioFailure, generic_failure};
use crate::state::ServerState;

pub(super) async fn vertex_speech(
    server: &ServerState,
    deployment: &ChatDeployment,
    request: SpeechRequest<'_>,
    mint: &dyn MintAccessToken,
) -> Result<SpeechResponse, AudioFailure> {
    let mut logging = call_logging(server, "speech", request.model).map_err(|error| {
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
pub(crate) async fn transcribe_vertex_audio(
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
