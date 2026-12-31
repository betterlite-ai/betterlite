use super::{ProductionCalls, ProviderCall};
use crate::api::audio_routes::calls::{
    AudioCalls, AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput,
    TranscriptionCallInput, generic_failure,
};
use async_trait::async_trait;
use betterlite_openai::chat::deployment::ChatDeployment;
use std::collections::{BTreeMap, BTreeSet};
use std::ptr;
use std::sync::Arc;
use std::sync::OnceLock;

use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::api::rerank_operations::logging;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::state::ServerState;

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
    // the caller loads the cost map once per call and holds it while the context borrows its catalog
    pub(super) fn context<'state>(
        &'state self,
        catalog: &'state ModelCatalog,
    ) -> ResolutionContext<'state> {
        ResolutionContext {
            catalog,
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
pub(crate) trait AudioContext: Send + Sync {
    fn server(_source: &Arc<Self>) -> Option<&Arc<ServerState>> {
        None
    }

    fn resources(&self) -> (&ChatExecutor, Option<&ServerState>);

    fn bound(&self, model: &str) -> Option<&ChatDeployment> {
        let [row] = self.resources().0.deployments.as_slice() else {
            return None;
        };
        (row.model_group == model).then_some(row)
    }
}

impl AudioContext for ChatExecutor {
    fn resources(&self) -> (&ChatExecutor, Option<&ServerState>) {
        (self, None)
    }
}

impl AudioContext for ServerState {
    fn server(source: &Arc<Self>) -> Option<&Arc<ServerState>> {
        Some(source)
    }

    fn resources(&self) -> (&ChatExecutor, Option<&ServerState>) {
        (&self.executor, Some(self))
    }
}

#[async_trait]
impl<Context: AudioContext> AudioCalls for ProductionCalls<Context> {
    fn server(&self) -> Option<&Arc<ServerState>> {
        Context::server(&self.executor)
    }
    async fn speech(&self, call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure> {
        let (provider, row) = self.standalone(call.model)?;
        provider.speech(row, call).await
    }
    async fn transcription(
        &self,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure> {
        let (provider, row) = self.standalone(call.model)?;
        provider.transcription(row, call).await
    }
}

impl<Context: AudioContext> ProductionCalls<Context> {
    // An isolated provider port without a mounted router has exactly one fixed target.
    fn standalone(
        &self,
        model: &str,
    ) -> Result<(ProviderCall<'_, Context>, &ChatDeployment), AudioFailure> {
        let Some(row) = self.executor.bound(model) else {
            return Err(AudioFailure::Other(generic_failure(
                format!("no model_list entry is named {model}"),
                None,
                Some(String::from("model")),
                Some(400),
                None,
            )));
        };
        let rows = &self.executor.resources().0.deployments;
        let provider = ProviderCall {
            index: rows
                .iter()
                .position(|candidate| ptr::addr_eq(candidate, row)),
            executor: self.executor.as_ref(),
            vertex_mint: &self.vertex_mint,
            cache: &self.cache,
            headers: OnceLock::new(),
        };
        Ok((provider, row))
    }
}
