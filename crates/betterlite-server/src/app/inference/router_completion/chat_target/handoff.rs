use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer,
    TextCallMode,
};
use betterlite_logging::logging_failure::FailureClock;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::chat::{ChatRequest, RequestError, client_mock};
use betterlite_openai::completion_chat_bridge::ChatEndpoint;
use betterlite_provider::openai_dispatch::OpenAi;
use betterlite_provider::openai_dispatch::transport::{ClientAnswer, ProviderAnswer as _};
use betterlite_provider::operation::{
    ChatOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::prepared::{PreparedRequest, Upstream};
use betterlite_provider::provider::{Adapter as _, Provider};
use betterlite_provider::transform_retry::{TransformOnUnprocessable as _, TransformRetry};
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::completion_call::target::CompletionTarget;
use chrono::{DateTime, FixedOffset};

use crate::proxy_logging::failure_ports::runtime::FailureRuntime;
use crate::routes::chat::streaming::{ChatCalls, recovery};
use crate::server::chat_setup::provider_call::chat_error;
use crate::server::error::chat_failure;

impl FailureClock for FailureRuntime {
    fn now(&self) -> DateTime<FixedOffset> {
        self.clock.now()
    }
}

pub(super) fn attach<'call>(
    target: &mut CompletionTarget<'_>,
    calls: Arc<ChatCalls>,
    log: Option<(&'call LoggingHandle, Arc<dyn FailureClock>)>,
) -> Option<&'call LoggingHandle> {
    let (handle, clock) = log?;
    target.calls = Arc::new(TimedProvider {
        calls,
        state: Arc::clone(&handle.state),
        clock,
        timer: Arc::clone(&target.clock),
    });
    Some(handle)
}

struct TimedProvider {
    calls: Arc<ChatCalls>,
    state: Arc<Mutex<LoggingState>>,
    clock: Arc<dyn FailureClock>,
    timer: Arc<dyn WrapperClock>,
}

struct OpenAiReply {
    result: OperationResult,
    headers: HeaderMap,
    elapsed: Duration,
}

impl TimedProvider {
    fn record_start(&self) {
        let started = Json::Text(self.clock.now().to_rfc3339());
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .model_call_details
            .insert("api_call_start_time".to_owned(), started);
    }

    async fn timed_reply(
        &self,
        call: &ChatCallInput<'_>,
        control: ControlOptions,
        operation: fn(Box<ChatOperation>) -> OperationRequest,
    ) -> Result<Option<OpenAiReply>, ChatFailure> {
        let deployment = &call.deployment;
        if Provider::slug(deployment) != OpenAi::NAME {
            self.record_start();
            return Ok(None);
        }
        let executor = &self.calls.executor;
        let mocks = &executor.mock;
        let (response, tools) = client_mock(&call.request.passthrough, mocks.permission)
            .map_err(|source| ChatFailure::Route(ChatError::from(RequestError::Body { source })))?;
        let configured = mocks.responses.get(&deployment.model_id);
        let count = call.request.choice_count;
        if resolve_mock(configured, response.as_ref(), tools.as_deref(), count).is_some() {
            return Ok(None);
        }
        let root = &executor.client;
        let client = root.deployments.get(&deployment.model_id).unwrap_or(root);
        let transport = ClientAnswer {
            client: client.clone(),
        };
        let mut inputs = Deployment::from_chat(deployment);
        inputs.openai_system_messages_first = self.calls.system_messages_first;
        inputs.regional = Some(Arc::clone(&self.calls.regional));
        let request = operation(Box::new(ChatOperation {
            model: inputs.model.clone(),
            request: merged_request(deployment, call.request),
            control,
        }));
        self.openai(&transport, &inputs, &request)
            .await
            .map(Some)
            .map_err(chat_error)
            .map_err(chat_failure)
    }

    async fn send(
        &self,
        client: &ClientAnswer,
        request: &PreparedRequest,
    ) -> Result<Upstream, OperationError> {
        self.record_start();
        client.answer(request).await
    }

    async fn openai(
        &self,
        client: &ClientAnswer,
        inputs: &Deployment,
        request: &OperationRequest,
    ) -> Result<OpenAiReply, OperationError> {
        let prepared = OpenAi.prepare(request, inputs, &self.calls.executor.catalog)?;
        let started = self.timer.monotonic();
        let mut upstream = self.send(client, &prepared).await?;
        // OpenAI allows one transformed resend. Its timeout starts after the rejected fields are removed.
        if prepared.retry() != TransformRetry::DISABLED
            && let Upstream::Buffered(response) = &upstream
            && OpenAi.should_retry(response, inputs)
        {
            let mut resend = prepared.clone();
            OpenAi.transform_request(&mut resend, response, inputs)?;
            upstream = self.send(client, &resend).await?;
        }
        let elapsed = self.timer.monotonic().saturating_sub(started);
        let headers = upstream.headers().clone();
        let result = OpenAi.decode(&prepared, upstream)?;
        Ok(OpenAiReply {
            result,
            headers,
            elapsed,
        })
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
        let Some(reply) = self
            .timed_reply(&call, control, OperationRequest::Chat)
            .await?
        else {
            return self.calls.complete(call, control).await;
        };
        let model = call.request.model.as_deref();
        let (completion, upstream_headers) =
            recovery::completed(&self.calls, reply.result, reply.headers, model).await?;
        let body = serde_json::to_vec(&completion)
            .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
        Ok(ChatCompletionAnswer {
            body,
            upstream_headers,
            upstream_time: reply.elapsed,
        })
    }

    async fn stream(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        let Some(reply) = self
            .timed_reply(&call, control, OperationRequest::Stream)
            .await?
        else {
            return self.calls.stream(call, control).await;
        };
        if let OperationResult::OutputLimit { sent } = &reply.result {
            return recovery::stream(&self.calls, sent, reply.headers, reply.elapsed).await;
        }
        let OperationResult::Stream(stream) = reply.result else {
            return Err(ChatFailure::Mismatched);
        };
        Ok(ChatStreamAnswer {
            body: stream.body_stream(),
            upstream_headers: reply.headers,
            upstream_time: reply.elapsed,
        })
    }

    async fn text(
        &self,
        call: ChatCallInput<'_>,
        mode: TextCallMode,
    ) -> Result<ChatResult, ChatFailure> {
        self.record_start();
        self.calls.text(call, mode).await
    }
}
