mod tests;
use super::convert::{
    CallWire, OutcomeParts, ProbeCall, SessionWire, TokenCall, outcome_parts, parse,
};
use super::deployments;
use super::error::SessionError;
use super::facts::{CatalogFacts, SessionMetadata};
use super::ports::{IdentityStream, LocalCounter, SystemClock, SystemIds, TokioSleeper};
use super::setup::{
    DEFAULT_MEDIUM_THINKING_BUDGET, global_credentials, mcp_transports, openai_defaults,
    outbound_client, redactor, runtime_config,
};
use super::targets::{self, CallScope, TargetSpec};
use betterlite_config::loader::startup::process_environment;
use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::environment_validation::probe::{check_valid_key, valid_model};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::ports::{IdSource, WrapperClock};
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::completion_call::error::{CompletionCallError, into_call_error};
use betterlite_sdk::completion_call::probe::CompletionProbe;
use betterlite_sdk::completion_call::target::CompletionTarget;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_call::tokens::{
    TokenCountRequest, TokenCountResponse, count_tokens,
};
use betterlite_sdk::completion_request::args::{CompletionArgs, CompletionSettings};
use betterlite_sdk::completion_request::ports::{ProviderLookup, RetainedPricing};
use betterlite_sdk::completion_request::prepare_completion;
use betterlite_sdk::mcp_loop::runner::ChatMcpRunner;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use pyo3_async_runtimes::tokio::get_runtime;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
const PROBE_TIMEOUT: Duration = Duration::from_secs(600);
// The MCP loop stamps tool logs and loop metadata from the session clock.
fn now_seconds() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
}
// One probe, two questions: litellm.utils.valid_model and utils.check_valid_key differ only in what they ask.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ProbeCheck {
    Model,
    Key,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeAnswer {
    Valid,
    Invalid,
}
// Everything one Python session owns: the environment snapshot, the HTTP client and the catalog it resolves against.
pub(crate) struct SessionCore {
    environment: BTreeMap<String, String>,
    facts: CatalogFacts,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    pub(crate) defaults: OpenAiDefaults,
    client: ProxiedClient,
    counter: Counter,
    capabilities: CatalogCapabilities,
    model_sets: ProviderModelSets,
    ids: Arc<dyn IdSource>,
    clock: Arc<dyn WrapperClock>,
    sleeper: TokioSleeper,
    pub(crate) pricing: Arc<RetainedPricing>,
    medium_thinking_budget: u32,
    pub(crate) mcp: ChatMcpRunner,
}
impl SessionCore {
    pub(crate) fn build(text: &str) -> Result<Self, SessionError> {
        let wire: SessionWire = parse(text)?;
        let environment = wire.environment.unwrap_or_else(process_environment);
        let client = outbound_client(&environment)?;
        let transports = mcp_transports(&environment)?;
        let model_cost = Arc::new(CatalogStore::bundled());
        let catalog = Arc::clone(&model_cost.load().catalog);
        let completion = CompletionCatalog::new(&catalog);
        let mut model_sets = ProviderModelSets::default();
        model_sets.add_known_models(&catalog);
        let counter = runtime_counter(&runtime_config(), &Arc::new(client.clone()), &model_cost)
            .map_err(|source| SessionError::Tokenizer { source })?;
        Ok(Self {
            defaults: openai_defaults(&environment),
            mcp: ChatMcpRunner::new(
                wire.mcp_servers,
                &transports,
                now_seconds,
                ApiLimits::default(),
                get_runtime().handle().clone(),
            )?,
            environment,
            facts: CatalogFacts { catalog },
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            client,
            counter,
            capabilities: CatalogCapabilities {
                chat_models: completion.chat_models,
                text_models: completion.text_models,
            },
            model_sets,
            ids: Arc::new(SystemIds),
            clock: Arc::new(SystemClock::new()),
            sleeper: TokioSleeper,
            pricing: Arc::default(),
            medium_thinking_budget: wire
                .medium_thinking_budget
                .unwrap_or(DEFAULT_MEDIUM_THINKING_BUDGET),
        })
    }
    pub(crate) fn resolve(
        &self,
        lookup: &ProviderLookup<'_>,
        globals: &GlobalCredentials,
    ) -> Result<ResolvedModel, ResolutionError> {
        resolve(
            &ResolutionRequest {
                model: lookup.model,
                custom_llm_provider: lookup.custom_llm_provider,
                api_base: lookup.api_base,
                api_key: lookup.api_key,
            },
            &self.context(globals),
        )
    }
    // the resolution context carries one snapshot of every outside value a get_llm_provider call reads
    pub(crate) fn context(&self, globals: &GlobalCredentials) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.facts.catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: globals.clone(),
        }
    }
    // the ports a call borrows for as long as its target lives, with litellm.api_key and api_base of this call
    fn scope(&self, globals: GlobalCredentials) -> CallScope<'_> {
        CallScope {
            metadata: SessionMetadata {
                core: self,
                globals,
            },
            bridge: targets::bridge(&self.facts),
            mcp: &self.mcp,
            sleeper: &self.sleeper,
            pricing: self.pricing.as_ref(),
        }
    }
    fn target<'scope>(
        &self,
        scope: &'scope CallScope<'scope>,
        settings: CompletionSettings,
        deployments: Vec<ChatDeployment>,
    ) -> Result<CompletionTarget<'scope>, CallError> {
        let spec = TargetSpec {
            settings,
            deployments,
            redactor: redactor()?,
            client: self.client.clone(),
            capabilities: self.capabilities.clone(),
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
        };
        Ok(targets::build(scope, spec))
    }
    pub(crate) async fn call(
        &self,
        mut wire: CallWire,
        acompletion: bool,
    ) -> Result<OutcomeParts, CallError> {
        deployments::prepare_fallbacks(&mut wire);
        let settings = wire.settings.into_settings(self.medium_thinking_budget);
        let globals = global_credentials(&settings);
        let deployments = deployments::all(self, &wire.arguments, &settings, &globals);
        let scope = self.scope(globals);
        let target = self.target(&scope, settings, deployments)?;
        let outcome = if acompletion {
            let callbacks: Vec<Arc<dyn AgenticCallback>> = Vec::new();
            let awaitable = AsyncCompletionTarget {
                inner: target,
                callbacks: &callbacks,
                fake_stream: &IdentityStream,
            };
            awaitable.call(wire.arguments, None).await
        } else {
            target.call(wire.arguments, None).await
        };
        outcome_parts(outcome?).map_err(|error| CallError::from(plain_error(&error.to_string())))
    }
    // completion() registers a call's prices before mock_completion raises, so a mock raised in Python prepares first
    pub(crate) async fn register_prices(&self, wire: CallWire) -> Result<(), CallError> {
        let settings = wire.settings.into_settings(self.medium_thinking_budget);
        let scope = self.scope(global_credentials(&settings));
        let target = self.target(&scope, settings, Vec::new())?;
        let mapped = |error: CompletionCallError, model: &str| {
            into_call_error(&error, model, "", &target.redactor)
        };
        let encoded = serde_json::to_value(&wire.arguments);
        let args: CompletionArgs = encoded
            .and_then(serde_json::from_value)
            .map_err(|error| mapped(CompletionCallError::from(error), ""))?;
        let model = args.model.clone().unwrap_or_default();
        let prepared = prepare_completion(&args, &target.settings, &target.ports).await;
        prepared.map_err(|error| mapped(CompletionCallError::from(error), &model))?;
        Ok(())
    }
    pub(crate) async fn count(&self, call: TokenCall) -> Result<TokenCountResponse, CallError> {
        let metadata = SessionMetadata {
            core: self,
            globals: GlobalCredentials::default(),
        };
        let request = TokenCountRequest {
            model: &call.model,
            messages: call.messages.as_deref(),
            tools: call.tools.as_deref(),
            system: call.system.as_deref(),
            api_key: call.api_key.as_ref(),
            api_base: call.api_base.as_deref(),
        };
        let local = LocalCounter {
            counter: &self.counter,
        };
        let redactor = redactor()?;
        count_tokens(&request, &metadata, None, &local)
            .await
            .map_err(|error| into_call_error(&error, &call.model, "", &redactor))
    }
    pub(crate) async fn probe(
        &self,
        call: &ProbeCall,
        check: ProbeCheck,
    ) -> Result<ProbeAnswer, CallError> {
        let settings = CompletionSettings::default();
        let globals = global_credentials(&settings);
        let deployments = deployments::all(self, &call.arguments(), &settings, &globals);
        let Some(found) = deployments.first() else {
            return Ok(ProbeAnswer::Invalid);
        };
        let api_base = Some(found.api_base.clone());
        let api_key = found.api_key.clone();
        let scope = self.scope(globals);
        let target = self.target(&scope, settings, deployments)?;
        let probe = CompletionProbe {
            client: &self.client,
            completion: &target,
            api_base,
            api_key: api_key.clone(),
            timeout: PROBE_TIMEOUT,
        };
        let answer = match check {
            ProbeCheck::Model => valid_model(&probe, &self.model_sets, &call.model)
                .await
                .is_ok(),
            ProbeCheck::Key => match &api_key {
                Some(key) => check_valid_key(&probe, &call.model, key).await,
                None => false,
            },
        };
        Ok(if answer {
            ProbeAnswer::Valid
        } else {
            ProbeAnswer::Invalid
        })
    }
}
