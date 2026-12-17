use std::collections::{BTreeMap, BTreeSet};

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
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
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
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::api::audio_routes::calls::{AudioFailure, TranscriptionCallInput};
use crate::state::ServerState;

const OPENAI_MAX_RETRIES: u32 = 2;

pub(super) fn openai_model<'deployment>(
    deployment: &'deployment ChatDeployment,
    providers: &[&str],
) -> Result<Option<&'deployment str>, AudioFailure> {
    if let Provider::OpenAi { model } = &deployment.provider {
        return Ok(Some(model.as_str()));
    }
    if !has_slug(&deployment.litellm_model, providers) {
        return Err(super::unsupported(deployment));
    }
    Ok(None)
}

pub(super) fn connection_base(deployment: &ChatDeployment) -> SpeechConnection {
    let api_base = Some(deployment.api_base.clone()).filter(|base| !base.is_empty());
    SpeechConnection {
        api_key: deployment.api_key.clone(),
        api_base,
        timeout: deployment.timeout,
        max_retries: OPENAI_MAX_RETRIES,
        organization: deployment.organization.clone(),
        project: None,
        environment_organization: None,
        environment_project: None,
        client: None,
        shared_session: None,
    }
}

pub(super) fn transcription_connection(deployment: &ChatDeployment) -> TranscriptionConnection {
    let base = connection_base(deployment);
    TranscriptionConnection {
        api_key: base.api_key,
        environment_api_key: None,
        api_base: base.api_base,
        timeout: base.timeout,
        max_retries: base.max_retries,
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

pub(super) fn has_slug(model: &str, slugs: &[&str]) -> bool {
    model
        .split('/')
        .next()
        .is_some_and(|slug| slugs.contains(&slug))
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
