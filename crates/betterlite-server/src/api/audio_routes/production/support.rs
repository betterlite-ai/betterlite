use super::provider_error::client_failure;
use super::{ProductionCalls, ProviderCall};
use crate::api::audio_routes::calls::{
    AudioCalls, AudioFailure, ServedSpeech, ServedTranscription, SpeechCallInput,
    TranscriptionCallInput, generic_failure,
};
use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::runway::speech::response::task_limits;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_openai::chat::deployment::ChatDeployment;
use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::OnceCell;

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
use betterlite_redact::secret::Redactor;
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

pub(super) async fn build_client(
    state: &ServerState,
    tls: TlsPolicy,
    limits: TransportLimits,
    policy: Arc<ProxyPolicy>,
) -> Result<ProxiedClient, AudioFailure> {
    let shared = &state.shared.client;
    // Applying TLS policy can read SSL_CERT_FILE synchronously.
    let mut client = shared
        .tracker
        .spawn_blocking(move || {
            let builder = apply_policy(base_builder(), &tls)?;
            ProxiedClient::build(builder, &policy, limits).map_err(TlsError::Http)
        })
        .await
        .map_err(client_failure)?
        .map_err(client_failure)?;
    client.tracker = shared.tracker.clone();
    client.network_mock = shared.network_mock;
    Ok(client)
}

pub(super) async fn task_client(
    state: &ServerState,
    environment: &BTreeMap<String, String>,
    verification: Option<&TlsPolicy>,
) -> Result<ProxiedClient, AudioFailure> {
    let limits =
        task_limits(state.config.sections.routing_timeouts.global).map_err(client_failure)?;
    let tls = verification
        .cloned()
        .map_or_else(|| TlsPolicy::resolve(&state.config, environment, None), Ok)
        .map_err(client_failure)?;
    build_client(state, tls, limits, Arc::new(resolve_httpx(environment))).await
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

pub(crate) fn pre_post_env(state: &ServerState) -> PrePostEnv<'_> {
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

// a handler awaits with the call's state borrowed mutably, so the shared slot holds a blank state until the handler puts the call's back
pub(super) fn lend(
    redactor: &Redactor,
    slot: &Mutex<LoggingState>,
) -> Result<LoggingState, LoggingStateError> {
    let blank = logging::logging_state(redactor, "", "", "", &IndexMap::new())?;
    let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(mem::replace(&mut *held, blank))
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

    fn bound(&self, model: &str) -> Option<(usize, &ChatDeployment)> {
        let [row] = self.resources().0.deployments.as_slice() else {
            return None;
        };
        (row.model_group == model).then_some((0, row))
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
        let logging = self.unlogged("aspeech", call.model)?;
        let (provider, row) = self.standalone(call.model, &logging)?;
        Box::pin(provider.speech(row, call)).await
    }
    async fn transcription(
        &self,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure> {
        let logging = self.unlogged("atranscription", call.model)?;
        let (provider, row) = self.standalone(call.model, &logging)?;
        provider.transcription(row, call).await
    }
}

impl<Context: AudioContext> ProductionCalls<Context> {
    fn unlogged(&self, call_type: &str, model: &str) -> Result<Mutex<LoggingState>, AudioFailure> {
        let (executor, _) = self.executor.resources();
        let redactor = &executor.redactor;
        logging::logging_state(redactor, call_type, model, "", &IndexMap::new())
            .map(Mutex::new)
            .map_err(|error| {
                AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
            })
    }

    fn standalone<'call>(
        &'call self,
        model: &str,
        logging: &'call Mutex<LoggingState>,
    ) -> Result<(ProviderCall<'call, Context>, &'call ChatDeployment), AudioFailure> {
        let Some((index, row)) = self.executor.bound(model) else {
            let message = format!("no model_list entry is named {model}");
            let field = Some("model".to_owned());
            let error = generic_failure(message, None, field, Some(400), None);
            return Err(AudioFailure::Other(error));
        };
        let provider = ProviderCall {
            shared_base: false,
            index: Some(index),
            executor: self.executor.as_ref(),
            vertex_mint: &self.vertex_mint,
            cache: &self.cache,
            headers: OnceCell::new(),
            completion: OnceCell::new(),
            logging,
        };
        Ok((provider, row))
    }
}

pub(super) fn speech_log(
    redactor: &Redactor,
    slot: &Mutex<LoggingState>,
) -> Result<LoggingState, AudioFailure> {
    lend(redactor, slot).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })
}
