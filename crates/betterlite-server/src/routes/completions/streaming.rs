use betterlite_bedrock::aws_endpoints::live_reads::{AttemptKeys, AwsEnvironment};
use betterlite_provider::bedrock_dispatch::BedrockChatResult;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_core::operation::text_completion::{TextCompletionCallInput, TextCompletionFailure};
use betterlite_core::operation::text_stream::{
    TextStreamAnswer, TextStreamFailure, TextStreamResult,
};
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
use betterlite_openai::text_completion_stream::decode_chat_events;
use betterlite_provider::azure_dispatch::call_environment::PrepareWithSecrets as _;
use betterlite_provider::operation::{
    ChatCompletion, ChatOperation, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::self_hosted_dispatch::gateway::TEXT_COMPLETION_ROUTE;
use futures_util::StreamExt as _;
use futures_util::stream;

use crate::routes::chat::call_hooks::RouteCall;
use crate::routes::chat::headers::success_headers;
use crate::routes::chat::streaming::recovery;
use crate::server::chat_setup::legacy_providers::handler;
use crate::server::chat_setup::provider_call::{
    CallError, Runtimes, chat_error, posted_error, vertex_operation,
};

use self::chunks::{ChatChunks, Origin, first_answer, frames_answer};
use self::frames::ChunkFrames;
use self::pump::{FrameSource, Pump, next_frame};
use self::system_first::system_messages_first;

use super::CompletionCalls;
use super::bridge::{MISMATCHED, converted};
use super::error::chat_call_failure;
use super::success_log::StreamExits;

// The route a chat stream serves: a text stream names its route to the self-hosted members
#[derive(Clone, Copy)]
pub(crate) enum StreamUsage {
    Chat,
    Text,
}

// what the stream's route adds to the provider call: its route and the runtimes it reaches
#[derive(Clone, Copy)]
pub(crate) struct StreamRoute<'runtime> {
    pub(crate) usage: StreamUsage,
    pub(crate) runtimes: Runtimes<'runtime>,
    // the selected Bedrock attempt's keys, which reach the signer on the call's deployment and never in the request
    pub(crate) aws_keys: Option<&'runtime AttemptKeys>,
    // where a caller asked to see each merged request this route hands its provider
    pub(crate) handoff: Option<&'runtime Mutex<Vec<ChatRequest>>>,
}

// the credentials stage keeps these keys and fills every live read around them
fn attempt_environment(keys: Option<&AttemptKeys>) -> Option<AwsEnvironment> {
    keys.map(|attempt| AwsEnvironment {
        region_name: None,
        region: None,
        runtime_endpoint: None,
        bearer_token: None,
        mantle_region: None,
        mantle_api_base: None,
        mantle_api_key: None,
        attempt_keys: Some(attempt.clone()),
    })
}

// What a stream hands its provider: the call's deployment, which alone carries the attempt's keys, and the merged request
fn provider_handoff(
    deployment: &ChatDeployment,
    request: &ChatRequest,
    route: StreamRoute<'_>,
    provider: &Provider,
) -> (Deployment, ChatRequest) {
    let mut inputs = route.runtimes.inputs(deployment);
    inputs.aws_environment = attempt_environment(route.aws_keys);
    let mut chat = merged_request(deployment, request);
    // atext_completion names its route, which native Lemonade's text_completion flag reads
    if matches!(route.usage, StreamUsage::Text) && matches!(provider, Provider::SelfHosted(_)) {
        chat.passthrough
            .insert(String::from(TEXT_COMPLETION_ROUTE), serde_json::json!(true));
    }
    // names only, since a passthrough value can be a caller's secret
    tracing::debug!(params = ?chat.passthrough.keys().collect::<Vec<_>>(), "stream handed to its provider");
    if let Some(handed) = route.handoff {
        handed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(chat.clone());
    }
    (inputs, chat)
}

// The chat endpoint reached for a chat-catalog deployment; routes/chat.rs keeps its streaming module private
pub(crate) async fn provider_stream(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &ChatRequest,
    control: ControlOptions,
    route: StreamRoute<'_>,
) -> Result<(OperationResult, HeaderMap), CallError<ChatError>> {
    let runtimes = route.runtimes;
    let provider = match Provider::from_deployment(deployment, runtimes.azure) {
        Ok(provider) => provider,
        Err(missing) => {
            let answered = handler::chat(runtimes.legacy, missing, deployment, request).await;
            return answered.map(|(result, headers, _)| (result, headers));
        }
    };
    let (mut inputs, chat) = provider_handoff(deployment, request, route, &provider);
    #[rustfmt::skip] // one line for the fallback keeps this dispatch within clippy's line limit
    let operation = match vertex_operation(executor, deployment, &chat, inputs.model.clone()) {
        Some(vertex) => vertex,
        None => OperationRequest::Stream(Box::new(ChatOperation { model: inputs.model.clone(), request: chat, control })),
    };
    let prepared = provider
        .prepare_with_secrets(&operation, &mut inputs, &executor.catalog)
        .await
        .map_err(chat_error)?;
    #[rustfmt::skip] // one line for the deployment's client keeps this dispatch within clippy's line limit
    let client = executor.client.deployments.get(&deployment.model_id).unwrap_or(&executor.client);
    let post_failure = |error| posted_error(&prepared, error, runtimes.logging);
    let sent = provider.execute(client, &prepared, &inputs).await;
    let answer = sent.map_err(post_failure)?;
    let upstream_headers = answer.headers().clone();
    let result = provider.decode(&prepared, answer).map_err(post_failure)?;
    Ok((result, upstream_headers))
}

// The completion route's stream headers: the text answer is an event stream the client reads at once
pub(super) async fn render(
    answer: TextStreamResult,
    deployment: &ChatDeployment,
    call: &RouteCall<'_>,
    exits: Option<Arc<StreamExits>>,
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
    let chunks = ChunkFrames {
        body: answer.body,
        end: exits,
    };
    let pump = stream::unfold(Pump::new(chunks), next_frame::<_, io::Error>);
    first_answer(pump.boxed(), &headers, call.include_call_id).await
}

// The completions suite pumps a bare ChatChunks, so the trait keeps the plain form its wrapper-free reader needs.
#[async_trait]
impl FrameSource<TextStreamFailure> for ChatChunks {
    type Item = Json;

    async fn fill(&mut self, pending: &mut VecDeque<Json>) -> Result<bool, TextStreamFailure> {
        self.fill_with(pending, None, false).await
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
            return Err(TextCompletionFailure::internal(MISMATCHED));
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
        return Err(TextCompletionFailure::internal(MISMATCHED));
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
    let route=StreamRoute{usage:StreamUsage::Text,runtimes:Runtimes{anthropic:calls.state.anthropic_runtime.runtime.as_ref().ok(),regional:None,self_hosted:calls.state.self_hosted_runtime.runtime.as_ref().ok(),subscription:Some(&calls.state.subscription_runtime),azure:&calls.state.azure_runtime.composition,logging:call.logging,legacy:Some(&calls.state.shared.legacy_providers),system_messages_first:system_messages_first(&calls.state.shared.config_sync.runtime_overrides,calls.state.config.sections.openai_chat_content.openai_system_messages_first)},aws_keys:None,handoff:None};
    #[rustfmt::skip]
    let (result, headers) = provider_stream(&calls.state.executor, &call.deployment, chat, control, route)
    .await
    .map_err(|error| chat_call_failure(error, calls, &call.deployment))?;
    if let OperationResult::OutputLimit { sent } = &result {
        return recovered_stream(calls, call.request, sent, headers, started.elapsed()).await;
    }
    let chunks = ChatChunks::new(
        result,
        &call.deployment,
        call.request.model.clone().unwrap_or_default(),
        include_usage(call.request),
    )
    .map_err(|error| chat_call_failure(error, calls, &call.deployment))?;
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
        return Err(TextCompletionFailure::internal(MISMATCHED));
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
pub(crate) mod frames;
pub(crate) mod pump;
pub(crate) mod system_first;
mod tests;
