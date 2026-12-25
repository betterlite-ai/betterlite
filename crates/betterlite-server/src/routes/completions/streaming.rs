use betterlite_provider::bedrock_dispatch::BedrockChatResult;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::message_utilities::response_streams::StreamError;
use betterlite_core::operation::text_completion::{TextCompletionCallInput, TextCompletionFailure};
use betterlite_core::operation::text_stream::{TextStreamAnswer, TextStreamResult};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_execution::CompletionAnswer;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_openai::text_completion_stream::{DONE_FRAME, decode_chat_events, without_nulls};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::azure_dispatch::call_environment::PrepareWithSecrets as _;
use betterlite_provider::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::gateway::TEXT_COMPLETION_ROUTE;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

use crate::routes::chat::call_hooks::RouteCall;
use crate::routes::chat::headers::success_headers;
use crate::routes::chat::streaming::recovery;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::provider_call::{CallError, chat_error, vertex_operation};

use self::chunks::{ChatChunks, Origin, first_answer, frames_answer};
use self::pump::{FrameSource, Pump, next_frame};

use super::CompletionCalls;
use super::bridge::{chat_call_failure, converted};

// The route whose upstream rules a chat stream follows: only the chat route's provider adds stream usage
#[derive(Clone, Copy)]
pub(crate) enum StreamUsage {
    Chat,
    Text,
}

// what the stream's route adds to the provider call: its usage rules and the runtimes it reaches
#[derive(Clone, Copy)]
pub(crate) struct StreamRoute<'runtime> {
    pub(crate) usage: StreamUsage,
    pub(crate) anthropic: Option<&'runtime Arc<AnthropicRuntime>>,
    pub(crate) regional: Option<&'runtime Arc<RegionalRuntime>>,
    pub(crate) self_hosted: Option<&'runtime Arc<SelfHostedRuntime>>,
    pub(crate) subscription: Option<&'runtime Arc<SubscriptionRuntime>>,
    pub(crate) azure: &'runtime Arc<Composition>,
    pub(crate) legacy: Option<&'runtime Arc<LegacyProviders>>,
}

// The chat endpoint reached for a chat-catalog deployment; routes/chat.rs keeps its streaming module private
pub(crate) async fn provider_stream(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &ChatRequest,
    control: ControlOptions,
    route: StreamRoute<'_>,
) -> Result<(OperationResult, HeaderMap), CallError<ChatError>> {
    let provider = Provider::from_deployment(deployment, route.azure).map_err(chat_error)?;
    let mut inputs = Deployment::from_chat(deployment);
    inputs.anthropic = route.anthropic.cloned();
    inputs.regional = route.regional.cloned();
    inputs.self_hosted = route.self_hosted.cloned();
    inputs.subscription = route.subscription.cloned();
    inputs.legacy = route.legacy.and_then(|all| all.inputs(deployment));
    let mut chat = merged_request(deployment, request);
    // atext_completion names its route, so the self-hosted params never ask it for usage in the general case
    if matches!(route.usage, StreamUsage::Text) && matches!(&provider, Provider::SelfHosted(_)) {
        chat.passthrough
            .insert(String::from(TEXT_COMPLETION_ROUTE), serde_json::json!(true));
    }
    #[rustfmt::skip] // one line for the fallback keeps this dispatch within clippy's line limit
    let operation = match vertex_operation(executor, deployment, &chat, inputs.model.clone()) {
        Some(vertex) => vertex,
        None => OperationRequest::Stream(Box::new(ChatOperation { model: inputs.model.clone(), request: chat, control })),
    };
    let mut prepared = provider
        .prepare_with_secrets(&operation, &mut inputs, &executor.catalog)
        .await
        .map_err(chat_error)?;
    // atext_completion asks for stream usage only under always_include_stream_usage, and only then keeps the options
    let keeps_usage = route
        .self_hosted
        .is_some_and(|runtime| runtime.always_include_stream_usage == Some(true));
    if matches!(route.usage, StreamUsage::Text) && request.stream_options.is_none() && !keeps_usage
    {
        strip_stream_usage(&mut prepared)?;
    }
    #[rustfmt::skip] // one line for the deployment's client keeps this dispatch within clippy's line limit
    let client = executor.client.deployments.get(&deployment.model_id).unwrap_or(&executor.client);
    let answer = provider
        .execute(client, &prepared, &inputs)
        .await
        .map_err(chat_error)?;
    let upstream_headers = answer.headers().clone();
    let result = provider.decode(&prepared, answer).map_err(chat_error)?;
    Ok((result, upstream_headers))
}

// the chat route's auto-injected usage options have no place in a bridged completion's provider body
fn strip_stream_usage(prepared: &mut PreparedRequest) -> Result<(), CallError<ChatError>> {
    let PreparedRequest::Stream(chat) = prepared else {
        return Ok(());
    };
    let Json::Object(mut fields) = serde_json::from_slice(&chat.http.body)
        .map_err(|source| chat_error(OperationError::Encode { source }))?
    else {
        return Ok(());
    };
    if fields.shift_remove("stream_options").is_some() {
        chat.http.body = serde_json::to_vec(&Json::Object(fields))
            .map_err(|source| chat_error(OperationError::Encode { source }))?;
    }
    Ok(())
}

// The completion route's stream headers: the text answer is an event stream the client reads at once
pub(super) async fn render(
    answer: TextStreamResult,
    deployment: &ChatDeployment,
    call: &RouteCall<'_>,
) -> Response {
    let empty = HeaderMap::new();
    let upstream = match Origin::from(deployment) {
        Origin::Bedrock => &answer.upstream_headers,
        Origin::Provider(_) => &empty,
    };
    let elapsed = call.started.elapsed();
    let mut headers = success_headers(upstream, deployment, call.id, answer.upstream_time, elapsed);
    if let Some(step) = &call.stepped {
        step.hooks.stream_headers(&step.data, &mut headers).await;
    }
    let chunks = ChunkFrames { body: answer.body };
    let pump = stream::unfold(Pump::new(chunks), next_frame::<_, io::Error>);
    first_answer(pump.boxed(), &headers, call.include_call_id).await
}

struct ChunkFrames {
    body: BoxStream<'static, Result<Json, StreamError>>,
}

#[async_trait]
impl FrameSource<io::Error> for ChunkFrames {
    type Item = Bytes;

    // A drained body still yields the [DONE] end marker the route's pump expects.
    async fn fill(&mut self, pending: &mut VecDeque<Bytes>) -> Result<bool, io::Error> {
        let Some(item) = self.body.next().await else {
            pending.push_back(Bytes::from_static(DONE_FRAME.as_bytes()));
            return Ok(true);
        };
        let chunk = item.map_err(io::Error::other)?;
        let value = serde_json::to_value(&chunk).map_err(io::Error::other)?;
        let failed = matches!(&chunk, Json::Object(fields) if fields.contains_key("error"));
        let payload = if failed { value } else { without_nulls(value) };
        let text = serde_json::to_string(&payload).map_err(io::Error::other)?;
        pending.push_back(Bytes::from(format!("data: {text}\n\n")));
        // a provider error event ends LiteLLM's stream on its own, without a [DONE]
        Ok(failed)
    }
}

// The completions suite pumps a bare ChatChunks, so the trait keeps the plain form its wrapper-free reader needs.
#[async_trait]
impl FrameSource<TextCompletionFailure> for ChatChunks {
    type Item = Json;

    async fn fill(&mut self, pending: &mut VecDeque<Json>) -> Result<bool, TextCompletionFailure> {
        self.fill_with(pending, None).await
    }
}

// the completion route's buffered chat answer: the provider's completion, or the output-limit 400's reply, converted
pub(super) async fn buffered(
    calls: &CompletionCalls,
    request: &CompletionRequest,
    answered: (OperationResult, HeaderMap, Duration),
) -> Result<CompletionAnswer, TextCompletionFailure> {
    let (result, headers, time) = answered;
    let (completion, recovered) = if let OperationResult::OutputLimit { sent } = &result {
        recovered_completion(calls, sent, headers, request.model.as_deref()).await?
    } else if let OperationResult::BedrockChat(BedrockChatResult::Complete(body)) = result {
        let chat = serde_json::from_slice(&body)
            .map_err(|error| TextCompletionFailure::internal(&error.to_string()))?;
        (ChatCompletion::OpenAi(Box::new(chat)), headers)
    } else {
        let OperationResult::Chat(completion) = result else {
            return Err(chat_call_failure(CallError::Mismatched, calls));
        };
        (completion, headers)
    };
    converted(completion, recovered, time)
}

async fn recovered_completion(
    calls: &CompletionCalls,
    sent: &JsonValue,
    headers: HeaderMap,
    model: Option<&str>,
) -> Result<(ChatCompletion, HeaderMap), TextCompletionFailure> {
    let Some(counter) = &calls.counter else {
        return Err(chat_call_failure(CallError::Mismatched, calls));
    };
    recovery::recovered_completion(&calls.state.executor, counter, sent, headers, model)
        .await
        .map_err(|failure| TextCompletionFailure::internal(&failure.to_string()))
}

// the same answer streamed: the provider's chat stream, or the two recovered frames, read as the route's chunks
pub(super) async fn streamed(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    chat: &ChatRequest,
    control: ControlOptions,
) -> Result<TextStreamAnswer, TextCompletionFailure> {
    let started = Instant::now();
    #[rustfmt::skip]
    let route=StreamRoute{usage:StreamUsage::Text,anthropic:calls.state.anthropic_runtime.runtime.as_ref().ok(),regional:None,self_hosted:calls.state.self_hosted_runtime.runtime.as_ref().ok(),subscription:Some(&calls.state.subscription_runtime),azure:&calls.state.azure_runtime.composition};
    #[rustfmt::skip]
    let (result, headers) = provider_stream(&calls.state.executor, &call.deployment, chat, control, route)
    .await
    .map_err(|error| chat_call_failure(error, calls))?;
    if let OperationResult::OutputLimit { sent } = &result {
        return recovered_stream(calls, call.request, sent, headers, started.elapsed()).await;
    }
    let chunks = ChatChunks::new(
        result,
        &call.deployment,
        call.request.model.clone().unwrap_or_default(),
        include_usage(call.request),
    )
    .map_err(|error| chat_call_failure(error, calls))?;
    let executor = Arc::clone(&calls.state.executor);
    Ok(frames_answer(chunks, headers, started.elapsed(), executor))
}

async fn recovered_stream(
    calls: &CompletionCalls,
    request: &CompletionRequest,
    sent: &JsonValue,
    headers: HeaderMap,
    upstream_time: Duration,
) -> Result<TextStreamAnswer, TextCompletionFailure> {
    let Some(counter) = &calls.counter else {
        return Err(chat_call_failure(CallError::Mismatched, calls));
    };
    let (frames, recovered) =
        recovery::recovered_frames(&calls.state.executor, counter, sent, headers)
            .await
            .map_err(|failure| TextCompletionFailure::internal(&failure.to_string()))?;
    let mut parser = SseParser::default();
    let mut events = Vec::new();
    for frame in frames {
        let parsed = parser
            .push(&frame)
            .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
        events.extend(parsed);
    }
    events.extend(parser.finish());
    let model = request.model.as_deref().unwrap_or_default();
    let chunks = decode_chat_events(&events, model, include_usage(request))
        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
    Ok(TextStreamAnswer {
        body: stream::iter(chunks.into_iter().map(Ok)).boxed(),
        upstream_headers: recovered,
        upstream_time,
    })
}

fn include_usage(request: &CompletionRequest) -> bool {
    request
        .stream_options
        .as_ref()
        .is_some_and(|chosen| chosen.include_usage == Some(true))
}

pub(crate) mod chunks;
pub(crate) mod pump;
mod tests;
