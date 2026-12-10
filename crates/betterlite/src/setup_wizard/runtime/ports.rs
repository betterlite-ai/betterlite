use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::params::{
    CallType, ParameterError, ParameterMapping, map_listed_parameters,
};
use betterlite_models::request_pricing::register::CustomPricingRequest;
use betterlite_models::resolution::{ResolutionError, ResolvedModel};
use betterlite_openai::openai_base_config::Object;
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
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(super) struct Ports {
    pub(super) resolved: ResolvedModel,
}
pub(super) struct Clock {
    pub(super) started: Instant,
}
impl IdSource for Clock {
    fn next_call_id(&self) -> String {
        Uuid::new_v4().to_string()
    }
}
impl WrapperClock for Clock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
    fn monotonic(&self) -> Duration {
        self.started.elapsed()
    }
}
impl ModelMetadata for Ports {
    fn resolve_provider(
        &self,
        _request: &ProviderLookup<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        Ok(self.resolved.clone())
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
        map_listed_parameters(
            &["max_tokens"],
            request.model,
            CallType::ChatCompletion,
            request.parameters,
            request.policy,
        )
    }
}
// Wizard probes have only a user message and max_tokens; no prompt, pricing or callback is configured.
#[async_trait]
impl PromptManagement for Ports {
    fn seed_cache_control(
        &self,
        _request: &CacheSeedRequest<'_>,
        _non_default_params: &mut JsonObject,
    ) {
    }
    fn should_run(
        &self,
        _prompt_id: Option<&str>,
        _non_default_params: &JsonObject,
        _tools: Option<&[Json]>,
    ) -> bool {
        false
    }
    async fn get_chat_completion_prompt(
        &self,
        _request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError> {
        Err(PromptManagementError {
            status_code: 400,
            message: "wizard probes have no managed prompt".to_owned(),
        })
    }
    async fn async_completion_prompt(
        &self,
        _request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError> {
        Err(PromptManagementError {
            status_code: 400,
            message: "wizard probes have no managed prompt".to_owned(),
        })
    }
}
#[async_trait]
impl PricingRegistration for Ports {
    async fn register_custom_pricing(
        &self,
        _request: &CustomPricingRequest<'_>,
    ) -> Result<(), PricingFailure> {
        Ok(())
    }
}
impl CompletionLogging for Ports {
    fn update_environment(&self, _update: &EnvironmentUpdate<'_>) {}
}
impl CompletionTimeout for Ports {
    fn resolve(
        &self,
        _request: &TimeoutRequest<'_>,
    ) -> Result<PreparedTimeout, CompletionRequestError> {
        Ok(PreparedTimeout::Seconds(30.0))
    }
}
impl ModelFacts for Ports {
    fn model_info(&self, _model: &str, _custom_llm_provider: &str) -> Option<Object> {
        None
    }
}
#[async_trait]
impl Sleeper for Ports {
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

mod tests;
