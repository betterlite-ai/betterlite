use std::time::{Duration, Instant};

use async_trait::async_trait;
use betterlite_core::api::chat_agentic_loop::{
    ChatLoopResult, LoggingHandle, fake_stream::FakeStreamPort,
};
use betterlite_models::decisions::Json;
use betterlite_models::request_pricing::register::CustomPricingRequest;
use betterlite_sdk::call_wrapper::ports::{IdSource, WrapperClock};
use betterlite_sdk::completion_call::ports::Sleeper;
use betterlite_sdk::completion_request::args::JsonObject;
use betterlite_sdk::completion_request::call::PreparedTimeout;
use betterlite_sdk::completion_request::error::{PricingFailure, RequestResult};
use betterlite_sdk::completion_request::ports::{
    CacheSeedRequest, CompletionLogging, CompletionTimeout, EnvironmentUpdate, PricingRegistration,
    PromptManagement, PromptManagementError, PromptOutcome, PromptRequest, TimeoutRequest,
};
use chrono::{DateTime, FixedOffset, Local};
use serde_json::value::RawValue;
use tokio::time::sleep;
use uuid::Uuid;

pub(super) struct Runtime {
    pub(super) start: Instant,
}

impl WrapperClock for Runtime {
    fn now(&self) -> DateTime<FixedOffset> {
        Local::now().fixed_offset()
    }

    fn monotonic(&self) -> Duration {
        self.start.elapsed()
    }
}

impl IdSource for Runtime {
    fn next_call_id(&self) -> String {
        Uuid::new_v4().to_string()
    }
}

#[async_trait]
impl Sleeper for Runtime {
    async fn sleep(&self, duration: Duration) {
        sleep(duration).await;
    }
}

pub(super) struct Deadline(pub(super) Duration);

impl CompletionTimeout for Deadline {
    fn resolve(&self, _request: &TimeoutRequest<'_>) -> RequestResult<PreparedTimeout> {
        Ok(PreparedTimeout::Seconds(self.0.as_secs_f64()))
    }
}

// Neither turn supplies a prompt id, custom prices or callback hooks.
impl CompletionLogging for Runtime {
    fn update_environment(&self, _update: &EnvironmentUpdate<'_>) {}
}

#[async_trait]
impl PricingRegistration for Runtime {
    async fn register_custom_pricing(
        &self,
        _prices: &CustomPricingRequest<'_>,
    ) -> Result<(), PricingFailure> {
        Ok(())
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

#[async_trait]
impl PromptManagement for Runtime {
    fn seed_cache_control(&self, _request: &CacheSeedRequest<'_>, _params: &mut JsonObject) {}

    fn should_run(
        &self,
        _prompt_id: Option<&str>,
        _params: &JsonObject,
        _tools: Option<&[Json]>,
    ) -> bool {
        false
    }

    async fn get_chat_completion_prompt(
        &self,
        request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError> {
        Ok(PromptOutcome {
            messages: request.messages,
            model: request.model,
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
