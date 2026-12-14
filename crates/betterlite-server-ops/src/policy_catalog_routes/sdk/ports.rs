use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use super::SdkSuggestModel;
use async_trait::async_trait;
use betterlite_core::api::chat_agentic_loop::{
    ChatLoopResult, LoggingHandle, fake_stream::FakeStreamPort,
};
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
use betterlite_openai::openai_base_config::{ModelFamily, Object, model_family};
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
use chrono::{DateTime, FixedOffset, Utc};
use serde_json::value::RawValue;
use tokio::time::sleep;
use uuid::Uuid;

impl SdkSuggestModel {
    fn capabilities(&self, model: &str) -> BTreeSet<OpenAiCapability> {
        let mut flags = BTreeSet::new();
        if self.chat.capabilities.is_catalog_model(model) {
            flags.insert(OpenAiCapability::CatalogModel);
        }
        let Some(entry) = self.catalog.entries.get(model) else {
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

    pub(super) fn parameters(
        &self,
        model: &str,
        provider: Option<&str>,
    ) -> Option<Vec<&'static str>> {
        let identity = match provider {
            Some(name) => name.parse::<ProviderId>().ok()?,
            None => {
                let resolved = self.resolved(model).ok()?;
                let ProviderIdentity::Known(known) = resolved.provider else {
                    return None;
                };
                known
            }
        };
        let name = model.strip_prefix("openai/").unwrap_or(model);
        let config = match model_family(name, &self.chat.capabilities) {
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
                capabilities: &self.capabilities(name),
            },
            base_model: None,
        }) {
            ParameterCapabilities::Absent => None,
            ParameterCapabilities::Listed(names) => Some(names),
        }
    }
}

impl ModelMetadata for SdkSuggestModel {
    fn resolve_provider(
        &self,
        request: &ProviderLookup<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        resolve(
            &ResolutionRequest {
                model: request.model,
                custom_llm_provider: request.custom_llm_provider,
                api_base: request.api_base,
                api_key: request.api_key,
            },
            &self.context(),
        )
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
        let listed = self.parameters(request.model, Some(request.custom_llm_provider));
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
        let info = self.catalog.metadata(model)?;
        serde_json::from_value(serde_json::to_value(info).ok()?).ok()
    }
}

// Direct suggestions have no managed prompts, request pricing, callbacks or streaming.
pub(super) struct Runtime(pub(super) Instant);
impl IdSource for Runtime {
    fn next_call_id(&self) -> String {
        Uuid::new_v4().to_string()
    }
}
impl WrapperClock for Runtime {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
    fn monotonic(&self) -> Duration {
        self.0.elapsed()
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
impl CompletionTimeout for Runtime {
    fn resolve(
        &self,
        _request: &TimeoutRequest<'_>,
    ) -> Result<PreparedTimeout, CompletionRequestError> {
        Ok(PreparedTimeout::Seconds(6000.0))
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
#[async_trait]
impl PromptManagement for Runtime {
    fn seed_cache_control(&self, _request: &CacheSeedRequest<'_>, _params: &mut JsonObject) {}
    fn should_run(&self, _id: Option<&str>, _params: &JsonObject, _tools: Option<&[Json]>) -> bool {
        false
    }
    async fn get_chat_completion_prompt(
        &self,
        request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError> {
        Ok(PromptOutcome {
            model: request.model,
            messages: request.messages,
            non_default_params: request.non_default_params,
        })
    }
    async fn async_completion_prompt(
        &self,
        request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError> {
        self.get_chat_completion_prompt(request).await
    }
}
