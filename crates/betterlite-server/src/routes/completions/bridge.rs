use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use betterlite_core::operation::chat::text_failure;
use betterlite_core::operation::text_completion::{
    ChatCallAnswer, ChatCallMode, TextCompletionCallInput, TextCompletionFailure,
    TextCompletionResult,
};
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_http::error::StreamReadError;
use betterlite_models::{controls::control_options::ControlOptions, decisions::Json};
use betterlite_openai::chat::{ChatRequest, response::ChatResponse};
use betterlite_openai::completion_chat_bridge::answer::text_completion_response;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_execution::{
    CompletionAnswer, CompletionCallAnswer, CompletionSend, failure::CompletionFailure,
    log::TracingCompletionLog,
};
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_provider::anthropic_dispatch::{AnthropicResult, gateway::reply::AnthropicReply};
use betterlite_provider::operation::{ChatCompletion, OperationResult};
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use betterlite_provider::regional_host_dispatch::gateway::{Regional, RegionalResult};
use betterlite_provider::self_hosted_dispatch::SelfHostedResult;
use futures_util::stream::{StreamExt as _, TryStreamExt as _};

use super::CompletionCalls;
use super::error::chat_call_failure;
use super::options::chat_input;
pub(super) use super::streaming::chunks::{ChatChunks, ChunkUsage};
use super::streaming::chunks::{Origin, chat_stream_answer, frames_answer};
use super::streaming::{self, StreamRoute, StreamUsage, provider_stream};
use crate::server::chat_setup::provider_call::{Runtimes, answer_chat};
use crate::server::error::failure_envelope;

pub(super) const MISMATCHED: &str = "the provider answered a different operation";

pub(super) async fn text_answer(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
) -> Result<TextCompletionResult, TextCompletionFailure> {
    let CompletionCallAnswer::Buffered(answer) = text_send(calls, call, false).await? else {
        return Err(TextCompletionFailure::internal(MISMATCHED));
    };
    Ok(text_result(answer))
}

pub(super) fn converted(
    completion: ChatCompletion,
    upstream_headers: HeaderMap,
    upstream_time: Duration,
) -> Result<CompletionAnswer, TextCompletionFailure> {
    let response = match completion {
        ChatCompletion::OpenAi(response) => *response,
        // the aiohttp adapter's shape keeps LiteLLM's choices and its zero usage, so its JSON reads back as the chat reply
        ChatCompletion::AiohttpOpenAi(response) => {
            let value = serde_json::to_value(*response)
                .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
            serde_json::from_value::<ChatResponse>(value)
                .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?
        }
    };
    Ok(CompletionAnswer {
        response: Box::new(text_completion_response(response)),
        upstream_headers,
        upstream_time,
    })
}

// LiteLLM's text arm names no stream when its client named none, unlike the chat route's explicit false.
fn mark_text_stream_absent(
    chat: &mut ChatRequest,
    call: &TextCompletionCallInput<'_>,
    runtimes: Runtimes<'_>,
) {
    if call.request.stream.is_none()
        && let Ok(
            Provider::Regional(Regional::Gigachat | Regional::Minimax | Regional::NlpCloud)
            | Provider::SelfHosted(_)
            | Provider::HostedPlatform(_)
            | Provider::OpenAi(_),
        ) = Provider::from_deployment(&call.deployment, runtimes.azure)
    {
        chat.passthrough.insert(
            String::from(TEXT_COMPLETION_STREAM_ABSENT),
            serde_json::Value::Bool(true),
        );
    }
}

pub(super) async fn chat_bridge(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    mode: ChatCallMode,
) -> Result<ChatCallAnswer, TextCompletionFailure> {
    // startup already refused a configuration whose regional runtime could not load
    let loaded = calls.state.regional_runtime.runtime.as_ref();
    let regional = loaded.map_err(|error| TextCompletionFailure::internal(&error.to_string()))?;
    let mut chat = chat_input(call.request)?;
    let control = ControlOptions::default();
    let content = &calls.state.config.sections.openai_chat_content;
    let runtimes = Runtimes {
        anthropic: Some(calls.anthropic()?),
        regional: Some(regional),
        self_hosted: calls.state.self_hosted_runtime.runtime.as_ref().ok(),
        subscription: Some(&calls.state.subscription_runtime),
        azure: &calls.state.azure_runtime.composition,
        logging: call.logging,
        legacy: Some(&calls.state.shared.legacy_providers),
        system_messages_first: content.openai_system_messages_first,
    };
    mark_text_stream_absent(&mut chat, call, runtimes);
    if matches!(mode, ChatCallMode::Streamed) {
        let stream = streamed_answer(calls, call, &chat, control, runtimes).await?;
        return Ok(ChatCallAnswer::Streamed(stream));
    }
    let executor = &calls.state.executor;
    let answered = answer_chat(executor, &chat, &call.deployment, control, runtimes).await;
    let (result, headers, time) =
        answered.map_err(|error| chat_call_failure(error, calls, &call.deployment))?;
    let answer = if let OperationResult::Anthropic(AnthropicResult::Reply(reply)) = result {
        anthropic_converted(reply, headers, time)?
    } else {
        streaming::buffered(calls, call.request, (result, headers, time)).await?
    };
    Ok(ChatCallAnswer::Buffered(text_result(answer)))
}

async fn streamed_answer(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    chat: &ChatRequest,
    control: ControlOptions,
    runtimes: Runtimes<'_>,
) -> Result<TextStreamAnswer, TextCompletionFailure> {
    if !matches!(
        Provider::from_deployment(&call.deployment, runtimes.azure),
        Ok(Provider::Anthropic(_)
            | Provider::Regional(_)
            | Provider::EmbeddingRerank(_)
            | Provider::HostedPlatform(_)
            | Provider::SelfHosted(_)
            | Provider::Subscription(_))
    ) {
        return streaming::streamed(calls, call, chat, control).await;
    }
    let executor = &calls.state.executor;
    let route = StreamRoute {
        usage: StreamUsage::Text,
        runtimes,
    };
    let started = Instant::now();
    let answered = provider_stream(executor, &call.deployment, chat, control, route).await;
    let (result, headers) =
        answered.map_err(|error| chat_call_failure(error, calls, &call.deployment))?;
    answered_stream(calls, call, result, headers, started.elapsed())
}

fn answered_stream(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    result: OperationResult,
    headers: HeaderMap,
    took: Duration,
) -> Result<TextStreamAnswer, TextCompletionFailure> {
    let model = call.request.model.as_deref();
    let options = call.request.stream_options.as_ref();
    let usage = options.is_some_and(|flag| flag.include_usage == Some(true));
    if let OperationResult::Stream(stream) = result {
        let shared = Arc::clone(&calls.state.executor);
        return Ok(chat_stream_answer(*stream, model, usage, took, shared));
    }
    let (frames, chunk_usage) =
        if let OperationResult::SelfHosted(SelfHostedResult::Stream(frames)) = result {
            (frames, ChunkUsage::Chat(usage))
        } else if let OperationResult::Anthropic(AnthropicResult::Stream(frames))
        | OperationResult::Regional(RegionalResult::Stream(frames)) = result
        {
            (frames, ChunkUsage::Anthropic)
        } else {
            return Err(TextCompletionFailure::internal(MISMATCHED));
        };
    let chunks = ChatChunks {
        bytes: frames.map_err(StreamReadError::from).boxed(),
        parser: SseParser::default(),
        model: model.unwrap_or_default().to_owned(),
        usage: chunk_usage,
    };
    let shared = Arc::clone(&calls.state.executor);
    Ok(frames_answer(chunks, headers, took, shared))
}

// The Messages reply read back as the chat response LiteLLM's text conversion takes; its tool calls and thinking drop out.
pub(super) fn anthropic_converted(
    reply: Box<AnthropicReply>,
    upstream_headers: HeaderMap,
    upstream_time: Duration,
) -> Result<CompletionAnswer, TextCompletionFailure> {
    let mut dump = serde_json::to_value(reply)
        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
    // the chat response cannot read Anthropic's usage details and would drop its extras, so the reply's own dump is restored
    let usage = dump.as_object_mut().and_then(|map| map.remove("usage"));
    let chat = serde_json::from_value(dump)
        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
    let mut response = text_completion_response(chat);
    response.usage = serde_json::from_value(usage.unwrap_or_default())
        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
    Ok(CompletionAnswer {
        response: Box::new(response),
        upstream_headers,
        upstream_time,
    })
}

pub(super) async fn text_stream(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
) -> Result<TextStreamAnswer, TextCompletionFailure> {
    let CompletionCallAnswer::Streamed(answer) = text_send(calls, call, true).await? else {
        return Err(TextCompletionFailure::internal(MISMATCHED));
    };
    let named = call.request.model.as_deref().unwrap_or_default().to_owned();
    let origin = Origin::from(&call.deployment);
    let executor = Arc::clone(&calls.state.executor);
    let mut sent = false;
    let body = answer
        .stream
        .map(move |item| {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(error) => {
                    let text = error.to_string();
                    // after the first chunk a provider failure ends the stream on its mapped error frame, as a chat stream's does
                    let (StreamReadError::Provider(cause), true) = (text_failure(error), sent)
                    else {
                        return Err(TextCompletionFailure::new(500, None, text));
                    };
                    let redactor = Some(&executor.redactor);
                    return failure_envelope(&cause, &named, &origin, redactor)
                        .and_then(|envelope| serde_json::from_str(&envelope))
                        .map_err(|source| TextCompletionFailure::internal(&source.to_string()));
                }
            };
            sent = true;
            let value = shaped_chunk(chunk, &named)
                .map_err(|source| TextCompletionFailure::new(500, None, source.to_string()))?;
            serde_json::from_value::<Json>(value)
                .map_err(|source| TextCompletionFailure::new(500, None, source.to_string()))
        })
        .boxed();
    Ok(TextStreamAnswer {
        body,
        upstream_headers: answer.upstream_headers,
        upstream_time: answer.upstream_time,
    })
}

async fn text_send(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    streamed: bool,
) -> Result<CompletionCallAnswer, TextCompletionFailure> {
    let execution = &calls.execution;
    let agent_hosts = &calls
        .state
        .config
        .sections
        .compatible_provider_settings
        .agent_hosts;
    let transport = execution.text_transport(&call.deployment, call.request, streamed, agent_hosts);
    let built = transport.await.map_err(bridge_failure)?;
    let mut logger = TracingCompletionLog;
    let sent = execution.send(CompletionSend {
        deployment: &call.deployment,
        request: built,
        streamed,
        redactor: &calls.state.executor.redactor,
        logger: &mut logger,
    });
    sent.await.map_err(bridge_failure)
}

pub(super) fn text_result(answer: CompletionAnswer) -> TextCompletionResult {
    TextCompletionResult {
        response: answer.response,
        upstream_headers: answer.upstream_headers,
        upstream_time: answer.upstream_time,
    }
}

pub(super) fn bridge_failure(failure: CompletionFailure) -> TextCompletionFailure {
    TextCompletionFailure {
        status: failure.status,
        error_type: failure.error_type,
        param: failure.param,
        message: failure.message,
    }
}
