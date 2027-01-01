use opentelemetry::Context;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::SdkSuggestModel;
use super::provider::completion_provider;
use async_trait::async_trait;
use betterlite_core::api::chat_agentic_loop::{
    ChatLoopResult, LoggingHandle, fake_stream::FakeStreamPort,
};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::params::capabilities::{
    CapabilityQuery, ModelProjection, OpenAiCapability, OpenAiConfigTag, ParameterCapabilities,
    supported_parameters,
};
use betterlite_models::params::classification::{
    CHAT_STANDARD_PARAMETER_NAMES, RESERVED_PARAMETER_NAMES,
};
use betterlite_models::params::{
    CallType, ParameterError, ParameterMapping, map_listed_parameters,
};
use betterlite_models::request_pricing::register::CustomPricingRequest;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_openai::groq_chat::options::{SupportedParams, get_supported_openai_params};
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, ModelFamily, Object, OpenAiConfig, OpenAiSettings,
    model_family,
};
use betterlite_sdk::call_wrapper::ports::{IdSource, WrapperClock};
use betterlite_sdk::completion_call::ports::{ModelFacts, Sleeper};
use betterlite_sdk::completion_request::args::JsonObject;
use betterlite_sdk::completion_request::call::PreparedTimeout;
use betterlite_sdk::completion_request::error::{CompletionRequestError, PricingFailure};
use betterlite_sdk::completion_request::ports::{
    CacheSeedRequest, ChatPolicy, CompletionLogging, CompletionTimeout, EnvironmentUpdate,
    ModelMetadata, ParameterMappingRequest, PricingRegistration, PromptManagement,
    PromptManagementError, PromptOutcome, PromptRequest, ProviderLookup, TimeoutRequest,
};
use chrono::{DateTime, FixedOffset, Local};
use serde_json::value::RawValue;
use tokio::time::sleep;
use uuid::Uuid;

fn capabilities(
    sets: &CatalogCapabilities,
    catalog: &ModelCatalog,
    model: &str,
) -> BTreeSet<OpenAiCapability> {
    let mut flags = BTreeSet::new();
    if sets.is_catalog_model(model) {
        flags.insert(OpenAiCapability::CatalogModel);
    }
    let Some(entry) = catalog.entries.get(model) else {
        return flags;
    };
    let capabilities = &entry.fields.capabilities;
    let tools = &capabilities.tooling;
    let known = [
        (
            tools.supports_function_calling,
            OpenAiCapability::FunctionCalling,
        ),
        (
            tools.supports_parallel_calls,
            OpenAiCapability::ParallelToolCalls,
        ),
        (tools.supports_tool_choice, OpenAiCapability::ToolChoice),
        (
            tools.supports_response_schema,
            OpenAiCapability::ResponseSchema,
        ),
        (
            capabilities.reasoning.supports_none_reasoning_effort,
            OpenAiCapability::NoneReasoningEffort,
        ),
    ];
    flags.extend(
        known
            .into_iter()
            .filter(|(enabled, _)| enabled.unwrap_or(false))
            .map(|(_, flag)| flag),
    );
    flags
}

fn groq_params(
    model: &str,
    sets: &CatalogCapabilities,
    catalog: &ModelCatalog,
) -> Option<Vec<&'static str>> {
    let config = OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    get_supported_openai_params(&SupportedParams {
        model,
        config: &config,
        catalog: sets,
        capabilities: catalog,
    })
    .ok()
}

pub(super) fn listed_params(
    client: &SdkSuggestModel,
    model: &str,
    provider: Option<&str>,
) -> Option<Vec<&'static str>> {
    let snapshot = client.chat.model_cost.load();
    let sets = client.chat.capabilities(&snapshot);
    let identity = if let Some(name) = provider {
        name.parse::<ProviderId>().ok()?
    } else {
        let inferred = completion_provider(&sets, model);
        let resolved = client.resolved(&snapshot.catalog, model, inferred).ok()?;
        let ProviderIdentity::Known(known) = resolved.provider else {
            return None;
        };
        known
    };
    if identity == ProviderId::Groq {
        return groq_params(model, &sets, &snapshot.catalog);
    }
    let name = model.strip_prefix("openai/").unwrap_or(model);
    let config = match model_family(name, &sets) {
        ModelFamily::Gpt | ModelFamily::Audio => OpenAiConfigTag::Gpt,
        ModelFamily::OSeries => OpenAiConfigTag::OSeries,
        ModelFamily::GptReasoning => OpenAiConfigTag::Gpt5,
        ModelFamily::Unknown => OpenAiConfigTag::UnknownModel,
    };
    match supported_parameters(&CapabilityQuery {
        provider: identity,
        call_type: CallType::ChatCompletion,
        config,
        model: ModelProjection {
            model: name,
            capabilities: &capabilities(&sets, &snapshot.catalog, name),
        },
        base_model: None,
    }) {
        ParameterCapabilities::Absent => None,
        ParameterCapabilities::Listed(names) => Some(names),
    }
}

impl ModelMetadata for SdkSuggestModel {
    fn resolve_provider(
        &self,
        request: &ProviderLookup<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        let snapshot = self.chat.model_cost.load();
        let context = self.context(&snapshot.catalog);
        let mut lookup = ResolutionRequest {
            model: request.model,
            custom_llm_provider: request.custom_llm_provider,
            api_base: request.api_base,
            api_key: request.api_key,
        };
        // A registered endpoint wins over the model sets, even for a name retained after a reload.
        let resolved = resolve(&lookup, &context);
        if matches!(resolved, Err(ResolutionError::MissingProvider { .. }))
            && let Some(provider) =
                completion_provider(&self.chat.capabilities(&snapshot), request.model)
        {
            lookup.custom_llm_provider = Some(provider);
            return resolve(&lookup, &context);
        }
        resolved
    }

    fn chat_policy<'config>(
        &'config self,
        _model: &str,
        _provider: &str,
        _base_model: Option<&str>,
    ) -> ChatPolicy<'config> {
        ChatPolicy {
            translates_developer_role: false,
            mapper: None,
        }
    }

    fn parameter_mapping(
        &self,
        request: &ParameterMappingRequest<'_>,
    ) -> Result<ParameterMapping, ParameterError> {
        let listed = listed_params(self, request.model, Some(request.custom_llm_provider));
        let mut parameters = request.parameters.clone();
        parameters
            .passthrough
            .retain(|name, _| !RESERVED_PARAMETER_NAMES.contains(&name.as_str()));
        map_listed_parameters(
            listed.as_deref().unwrap_or(CHAT_STANDARD_PARAMETER_NAMES),
            request.model,
            CallType::ChatCompletion,
            &parameters,
            request.policy,
        )
    }
}
impl ModelFacts for SdkSuggestModel {
    fn model_info(&self, model: &str, _provider: &str) -> Option<Object> {
        let snapshot = self.chat.model_cost.load();
        let info = snapshot.catalog.metadata(model)?;
        serde_json::from_value(serde_json::to_value(info).ok()?).ok()
    }
}
pub struct Runtime {
    pub start: Instant,
}
impl IdSource for Runtime {
    fn next_call_id(&self) -> String {
        Uuid::new_v4().to_string()
    }
}
impl WrapperClock for Runtime {
    fn now(&self) -> DateTime<FixedOffset> {
        Local::now().fixed_offset()
    }
    fn monotonic(&self) -> Duration {
        self.start.elapsed()
    }
}
#[async_trait]
impl Sleeper for Runtime {
    async fn sleep(&self, duration: Duration) {
        sleep(duration).await;
    }
}
impl FakeStreamPort for Runtime {
    fn wrap_model_response(
        &self,
        response: Box<RawValue>,
        _model: &str,
        _provider: &str,
        _logging: &LoggingHandle<'_>,
    ) -> ChatLoopResult {
        ChatLoopResult::Response(response)
    }
}
impl CompletionLogging for Runtime {
    fn update_environment(&self, _update: &EnvironmentUpdate<'_>) {}
}
pub struct Deadline(pub Duration);
impl CompletionTimeout for Deadline {
    fn resolve(
        &self,
        _request: &TimeoutRequest<'_>,
    ) -> Result<PreparedTimeout, CompletionRequestError> {
        Ok(PreparedTimeout::Seconds(self.0.as_secs_f64()))
    }
}
#[async_trait]
impl PricingRegistration for Runtime {
    async fn register_custom_pricing(
        &self,
        _request: &CustomPricingRequest<'_>,
    ) -> Result<(), PricingFailure> {
        Ok(())
    }
}
type PromptPort = Arc<dyn PromptManagement + Send>;
type PromptResult = Result<PromptOutcome, PromptManagementError>;
enum PromptHook {
    Blocking,
    Async,
}
async fn dispatch_prompt(request: PromptRequest, hook: PromptHook) -> PromptResult {
    match (Context::current().get::<PromptPort>(), hook) {
        (Some(port), PromptHook::Blocking) => port.get_chat_completion_prompt(request).await,
        (Some(port), PromptHook::Async) => port.async_completion_prompt(request).await,
        (None, PromptHook::Blocking | PromptHook::Async) => Ok(PromptOutcome {
            model: request.model,
            messages: request.messages,
            non_default_params: request.non_default_params,
        }),
    }
}
#[async_trait]
impl PromptManagement for Runtime {
    fn seed_cache_control(&self, _request: &CacheSeedRequest<'_>, _params: &mut JsonObject) {}
    fn should_run(&self, id: Option<&str>, params: &JsonObject, tools: Option<&[Json]>) -> bool {
        Context::current()
            .get::<PromptPort>()
            .is_some_and(|port| port.should_run(id, params, tools))
    }
    async fn get_chat_completion_prompt(&self, request: PromptRequest) -> PromptResult {
        dispatch_prompt(request, PromptHook::Blocking).await
    }
    async fn async_completion_prompt(&self, request: PromptRequest) -> PromptResult {
        dispatch_prompt(request, PromptHook::Async).await
    }
}
