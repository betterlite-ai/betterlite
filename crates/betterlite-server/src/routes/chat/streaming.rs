use betterlite_provider::bedrock_dispatch::BedrockChatResult;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_config::types::Config;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer,
    TextCallMode,
};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField, is_unsafe_header_name};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::{ChatRequest, RequestError, client_mock};
use betterlite_openai::completion_chat_bridge::{
    ChatEndpoint, chat_endpoint, text_endpoint_model, text_request,
};
use betterlite_openai::text_completion_execution::failure::CompletionFailure;
use betterlite_openai::text_completion_execution::log::TracingCompletionLog;
use betterlite_openai::text_completion_execution::{
    CompletionCallAnswer, CompletionExecutor, CompletionSend,
};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::operation::OperationResult;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use tokio::sync::OnceCell;

use super::CallContext;
use super::headers::stream_headers;
use crate::routes::completions::streaming::chunks::bedrock_bytes;
use crate::routes::completions::streaming::{StreamRoute, StreamUsage, provider_stream};
use crate::server::chat_setup::provider_call::{Runtimes, answer_chat, control_options};
use crate::server::error::{ChatCallsError, chat_failure};
use crate::state::ServerState;

use self::mock::mock_stream;
use self::relay::{
    AnthropicAnswer, answered_result, anthropic_answer, relay_bytes, relayed_stream,
};

// the existing chat implementation, reached through the dispatch pipeline's port
pub(crate) struct ChatCalls {
    pub(crate) executor: Arc<ChatExecutor>,
    pub(crate) counter: Arc<Counter>,
    pub(crate) anthropic: Arc<AnthropicRuntime>,
    pub(crate) regional: Arc<RegionalRuntime>,
    pub(crate) self_hosted: Arc<SelfHostedRuntime>,
    pub(crate) subscription: Arc<SubscriptionRuntime>,
    pub(crate) azure: Arc<Composition>,
}

impl ChatCalls {
    pub(crate) fn new(
        config: &Config,
        executor: Arc<ChatExecutor>,
        state: &ServerState,
    ) -> Result<Self, ChatCallsError> {
        let counter = runtime_counter(
            config,
            &Arc::new(executor.client.clone()),
            &BundledCatalog::default().get(),
        )?;
        Ok(Self {
            executor,
            counter: Arc::new(counter),
            anthropic: state.anthropic_runtime.runtime.clone()?,
            regional: state.regional_runtime.runtime.clone()?,
            self_hosted: state.self_hosted_runtime.runtime.clone()?,
            subscription: Arc::clone(&state.subscription_runtime),
            azure: Arc::clone(&state.azure_runtime.composition),
        })
    }
}

#[async_trait]
impl ChatCall for ChatCalls {
    fn prepare(&self, request: &ChatRequest) -> Result<ControlOptions, ChatFailure> {
        control_options(request).map_err(ChatFailure::from)
    }

    async fn complete(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        let (result, upstream_headers, upstream_time) = answer_chat(
            &self.executor,
            call.request,
            &call.deployment,
            control,
            Runtimes {
                anthropic: Some(&self.anthropic),
                regional: Some(&self.regional),
                self_hosted: Some(&self.self_hosted),
                subscription: Some(&self.subscription),
                azure: &self.azure,
            },
        )
        .await
        .map_err(chat_failure)?;
        if let OperationResult::BedrockChat(BedrockChatResult::Complete(body)) = result {
            #[rustfmt::skip]
            return Ok(ChatCompletionAnswer{body,upstream_headers,upstream_time});
        }
        if matches!(result, OperationResult::Anthropic(_)) {
            let AnthropicAnswer::Reply(answer) =
                anthropic_answer(result, upstream_headers, upstream_time)?
            else {
                return Err(ChatFailure::Mismatched);
            };
            return Ok(answer);
        }
        let (completion, recovered) = recovery::completed(
            self,
            result,
            upstream_headers,
            call.request.model.as_deref(),
        )
        .await?;
        let body = serde_json::to_vec(&completion)
            .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
        #[rustfmt::skip]
        let answer=ChatCompletionAnswer { body, upstream_headers: recovered, upstream_time };
        Ok(answer)
    }

    async fn stream(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        let executor = &self.executor;
        if let Some(answered) = resolved_stream(executor, &call)? {
            return Ok(answered);
        }
        let started = Instant::now();
        let (result, upstream_headers) = provider_stream(
            executor,
            &call.deployment,
            call.request,
            control,
            StreamRoute {
                usage: StreamUsage::Chat,
                anthropic: Some(&self.anthropic),
                regional: Some(&self.regional),
                self_hosted: Some(&self.self_hosted),
                subscription: Some(&self.subscription),
                azure: &self.azure,
            },
        )
        .await
        .map_err(chat_failure)?;
        let upstream_time = started.elapsed();
        if matches!(result, OperationResult::Anthropic(_)) {
            let AnthropicAnswer::Stream(answer) =
                anthropic_answer(result, upstream_headers, upstream_time)?
            else {
                return Err(ChatFailure::Mismatched);
            };
            return Ok(answer);
        }
        if let OperationResult::OutputLimit { sent } = &result {
            return recovery::stream(self, sent, upstream_headers, upstream_time).await;
        }
        #[rustfmt::skip]
        let body = if let OperationResult::BedrockChat(BedrockChatResult::Stream(stream)) = result { bedrock_bytes(stream) } else { relayed_stream(result)? };
        #[rustfmt::skip]
        let answer=ChatStreamAnswer { body, upstream_headers, upstream_time };
        Ok(answer)
    }

    // main.py sends a text-completion deployment's chat request through the text endpoint
    fn endpoint(&self, deployment: &ChatDeployment) -> ChatEndpoint {
        chat_endpoint(deployment)
    }

    // The text endpoint's answer in the shape the route asked for; no provider headers reach the client.
    async fn text(
        &self,
        call: ChatCallInput<'_>,
        mode: TextCallMode,
    ) -> Result<ChatResult, ChatFailure> {
        let streamed = matches!(mode, TextCallMode::Streamed);
        let answered = bridged_send(self, &call, streamed).await?;
        answered_result(&self.executor, mode, answered, call.request)
    }
}

// the frames a mock answers a streaming call with, when this deployment has one
fn resolved_stream(
    executor: &ChatExecutor,
    call: &ChatCallInput<'_>,
) -> Result<Option<ChatStreamAnswer>, ChatFailure> {
    let (client_response, client_tool_calls) =
        client_mock(&call.request.passthrough, executor.mock.permission)
            .map_err(|source| ChatFailure::Route(ChatError::from(RequestError::Body { source })))?;
    let resolved = resolve_mock(
        executor.mock.responses.get(&call.deployment.model_id),
        client_response.as_ref(),
        client_tool_calls.as_deref(),
        call.request.choice_count,
    );
    let Some(plan) = resolved else {
        return Ok(None);
    };
    mock_stream(executor, &call.deployment, call.request, &plan).map(Some)
}

async fn bridged_send(
    calls: &ChatCalls,
    call: &ChatCallInput<'_>,
    streamed: bool,
) -> Result<CompletionCallAnswer, ChatFailure> {
    let model = text_endpoint_model(&call.deployment).ok_or(ChatFailure::Mismatched)?;
    let transport =
        text_request(&call.deployment, call.request, &model).map_err(completion_failure)?;
    let mut logger = TracingCompletionLog;
    let executor = CompletionExecutor {
        client: calls.executor.client.clone(),
        bundled_catalog: Arc::clone(&calls.executor.bundled_catalog),
        catalog: OnceCell::new(),
    };
    executor
        .send(CompletionSend {
            deployment: &call.deployment,
            request: transport,
            streamed,
            redactor: &calls.executor.redactor,
            logger: &mut logger,
        })
        .await
        .map_err(completion_failure)
}

// the chat route answers with the provider's own error envelope, as LiteLLM's exception path does
fn completion_failure(failure: CompletionFailure) -> ChatFailure {
    let body = ErrorResponse {
        error: ErrorObject {
            message: failure.message,
            error_type: failure.error_type.map_or(WireField::Null, WireField::Text),
            param: failure.param.map_or(WireField::Null, WireField::Text),
            code: WireField::Null,
        },
    };
    match serde_json::to_vec(&body) {
        Ok(encoded) => ChatFailure::Route(ChatError::Provider {
            response: Box::new(UpstreamResponse {
                status: failure.status,
                headers: HeaderMap::new(),
                body: encoded,
            }),
        }),
        Err(source) => ChatFailure::Route(ChatError::Encode { source }),
    }
}

pub(super) fn render_stream(
    answer: ChatStreamAnswer,
    deployment: &ChatDeployment,
    request: &ChatRequest,
    call: &CallContext<'_>,
) -> Response {
    let headers = stream_headers(
        &answer.upstream_headers,
        deployment,
        call.id,
        answer.upstream_time,
        call.started.elapsed(),
    );
    let projected = matches!(
        deployment.litellm_model.split_once('/'),
        Some(("bedrock" | "bedrock_mantle", _))
    );
    let stream_body = Body::from_stream(relay_bytes(answer.body, request, projected));
    (headers, stream_body).into_response()
}

#[rustfmt::skip]
pub(crate) fn failure_headers(upstream:&HeaderMap, deployment:&ChatDeployment, call:&CallContext<'_>, time:Duration) -> HeaderMap {
    let resolved=stream_headers(upstream,deployment,call.id,time,call.started.elapsed());
    let mut headers=HeaderMap::new();
    for (name,value) in &resolved {
        if !is_unsafe_header_name(name.as_str()) { headers.append(name.clone(),value.clone()); }
    }
    headers
}

mod mock;
pub(crate) mod recovery;
mod relay;
mod tests;
