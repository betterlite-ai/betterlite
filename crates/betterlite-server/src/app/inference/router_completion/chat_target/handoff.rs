use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer,
    TextCallMode,
};
use betterlite_logging::logging_failure::FailureClock;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::ChatEndpoint;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::{DateTime, FixedOffset};

use crate::proxy_logging::failure_ports::runtime::FailureRuntime;
use crate::routes::chat::streaming::ChatCalls;

impl FailureClock for FailureRuntime {
    fn now(&self) -> DateTime<FixedOffset> {
        self.clock.now()
    }
}

pub(super) fn provider_calls(
    calls: Arc<ChatCalls>,
    log: Option<(&LoggingHandle, Arc<dyn FailureClock>)>,
) -> (Arc<dyn ChatCall>, Option<&LoggingHandle>) {
    let Some((handle, clock)) = log else {
        return (calls, None);
    };
    let provider = TimedProvider {
        calls,
        state: Arc::clone(&handle.state),
        clock,
    };
    (Arc::new(provider), Some(handle))
}

struct TimedProvider {
    calls: Arc<ChatCalls>,
    state: Arc<Mutex<LoggingState>>,
    clock: Arc<dyn FailureClock>,
}

impl TimedProvider {
    // The caller's timeout window excludes deployment resolution and SDK request preparation.
    fn handoff(&self) -> &ChatCalls {
        let started = Json::Text(self.clock.now().to_rfc3339());
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .model_call_details
            .insert("api_call_start_time".to_owned(), started);
        &self.calls
    }
}

#[async_trait]
impl ChatCall for TimedProvider {
    fn prepare(&self, request: &ChatRequest) -> Result<ControlOptions, ChatFailure> {
        self.calls.prepare(request)
    }

    fn endpoint(&self, deployment: &ChatDeployment) -> ChatEndpoint {
        self.calls.endpoint(deployment)
    }

    async fn complete(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        self.handoff().complete(call, control).await
    }

    async fn stream(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        self.handoff().stream(call, control).await
    }

    async fn text(
        &self,
        call: ChatCallInput<'_>,
        mode: TextCallMode,
    ) -> Result<ChatResult, ChatFailure> {
        self.handoff().text(call, mode).await
    }
}
