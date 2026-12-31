use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer,
    TextCallMode,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_failure::FailureClock;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::chat::{ChatRequest, RequestError, client_mock};
use betterlite_openai::completion_chat_bridge::ChatEndpoint;
use betterlite_openai::small_chat_hosts::json_is_truthy;
use betterlite_provider::azure_dispatch::call_environment::PrepareWithSecrets as _;
use betterlite_provider::openai_dispatch::transport::{ClientAnswer, ProviderAnswer as _};
use betterlite_provider::operation::{ChatOperation, OperationError, OperationRequest};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::prepared::{PreparedRequest, Upstream};
use betterlite_provider::provider::Provider;
use betterlite_provider::transform_retry::{TransformOnUnprocessable, TransformRetry};
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::completion_call::target::CompletionTarget;
use chrono::{DateTime, FixedOffset};

use crate::proxy_logging::failure_ports::runtime::FailureRuntime;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::provider_call::{
    Runtimes, chat_error, posted_error, vertex_operation,
};
use crate::server::error::chat_failure;

mod reply;
mod text;

use self::reply::Reply;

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

impl TimedProvider {
    fn record_start(&self) {
        let started = Json::Text(self.clock.now().to_rfc3339());
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .model_call_details
            .insert("api_call_start_time".to_owned(), started);
    }

    fn inputs(&self, call: &ChatCallInput<'_>) -> Deployment {
        let calls = &self.calls;
        let runtimes = Runtimes {
            anthropic: Some(&calls.anthropic),
            regional: Some(&calls.regional),
            self_hosted: Some(&calls.self_hosted),
            subscription: Some(&calls.subscription),
            azure: &calls.azure,
            logging: call.logging,
            legacy: Some(&calls.legacy),
            system_messages_first: calls
                .overrides
                .get("openai_system_messages_first")
                .as_ref()
                .map_or(calls.system_first, json_is_truthy),
        };
        runtimes.inputs(&call.deployment)
    }

    fn operation(
        &self,
        call: &ChatCallInput<'_>,
        model: &str,
        control: ControlOptions,
    ) -> OperationRequest {
        let request = merged_request(&call.deployment, call.request);
        let executor = &self.calls.executor;
        if let Some(vertex) =
            vertex_operation(executor, &call.deployment, &request, model.to_owned())
        {
            return vertex;
        }
        let chat = Box::new(ChatOperation {
            model: model.to_owned(),
            request,
            control,
        });
        if call.request.stream {
            OperationRequest::Stream(chat)
        } else {
            OperationRequest::Chat(chat)
        }
    }

    fn mocked(&self, call: &ChatCallInput<'_>) -> Result<bool, ChatFailure> {
        let mocks = &self.calls.executor.mock;
        let (response, tools) = client_mock(&call.request.passthrough, mocks.permission)
            .map_err(|source| ChatFailure::Route(ChatError::from(RequestError::Body { source })))?;
        let configured = mocks.responses.get(&call.deployment.model_id);
        let count = call.request.choice_count;
        Ok(resolve_mock(configured, response.as_ref(), tools.as_deref(), count).is_some())
    }

    async fn timed_reply(
        &self,
        call: &mut ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<Option<Reply>, ChatFailure> {
        if let Some(key) = &self.calls.bedrock_key {
            call.deployment.model_id.clone_from(key);
        }
        if self.mocked(call)? {
            return Ok(None);
        }
        let deployment = &call.deployment;
        let executor = &self.calls.executor;
        // Unregistered providers go through ChatCalls' custom handler instead of the adapter pipeline.
        let Ok(provider) = Provider::from_deployment(deployment, &self.calls.azure) else {
            return Ok(None);
        };
        let mut inputs = self.inputs(call);
        let operation = self.operation(call, &inputs.model, control);
        let prepared = provider
            .prepare_with_secrets(&operation, &mut inputs, &executor.catalog)
            .await
            .map_err(chat_error)
            .map_err(chat_failure)?;
        let root = &executor.client;
        let client = root.deployments.get(&deployment.model_id).unwrap_or(root);
        let failed = |error| chat_failure(posted_error(&prepared, error, call.logging));
        let started = self.timer.monotonic();
        let upstream = self
            .execute(&provider, client, &prepared, &inputs)
            .await
            .map_err(failed)?;
        let elapsed = self.timer.monotonic().saturating_sub(started);
        let headers = upstream.headers().clone();
        Ok(Some(Reply {
            result: provider.decode(&prepared, upstream).map_err(failed)?,
            headers,
            elapsed,
        }))
    }

    async fn execute(
        &self,
        provider: &Provider,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        inputs: &Deployment,
    ) -> Result<Upstream, OperationError> {
        let hook: &dyn TransformOnUnprocessable = if let Provider::OpenAi(openai) = provider {
            openai
        } else if let Provider::AzureAi(foundry) = provider {
            foundry
        } else {
            self.record_start();
            return provider.execute(client, prepared, inputs).await;
        };
        // OpenAI and Foundry can resend once after their provider-specific request repair.
        let transport = ClientAnswer {
            client: client.clone(),
        };
        self.record_start();
        let upstream = transport.answer(prepared).await?;
        if prepared.retry() != TransformRetry::DISABLED
            && let Upstream::Buffered(response) = &upstream
            && response.status >= 400
            && hook.should_retry(response, inputs)
        {
            let mut resend = prepared.clone();
            hook.transform_request(&mut resend, response, inputs)?;
            self.record_start();
            return transport.answer(&resend).await;
        }
        Ok(upstream)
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
        mut call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        let Some(reply) = self.timed_reply(&mut call, control).await? else {
            return self.calls.complete(call, control).await;
        };
        reply
            .completed(&self.calls, call.request.model.as_deref())
            .await
    }

    async fn stream(
        &self,
        mut call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        if let Some(answer) = self.timed_reply(&mut call, control).await? {
            return answer.streamed(&self.calls).await;
        }
        self.calls.stream(call, control).await
    }

    async fn text(
        &self,
        call: ChatCallInput<'_>,
        mode: TextCallMode,
    ) -> Result<ChatResult, ChatFailure> {
        text::dispatch(self, call, mode).await
    }
}
