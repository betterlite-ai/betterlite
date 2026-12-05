use std::collections::VecDeque;
use std::io;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::HeaderMap;
use betterlite_core::operation::chat::{
    ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer, TextCallMode,
};
use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::completion_chat_bridge::answer;
use betterlite_openai::stream::SseParser;
use betterlite_openai::stream::chunk::{Chunk, ChunkError};
use betterlite_openai::text_completion_execution::{
    CompletionAnswer, CompletionCallAnswer, CompletionStreamAnswer,
};
use betterlite_openai::text_completion_stream::chat_chunk;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use betterlite_provider::anthropic_dispatch::AnthropicResult;
use betterlite_provider::anthropic_dispatch::gateway::reply::AnthropicReply;
use betterlite_provider::operation::OperationResult;
use betterlite_provider::regional_host_dispatch::gateway::RegionalResult;
use betterlite_provider::vertex_dispatch::VertexAiResult;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};

// ast-grep-ignore: no-long-names
use crate::model_listing::response::model_dump_with_preserved_fields;
use crate::routes::completions::streaming::pump::{FrameSource, Pump, next_frame};
use crate::stream_chunks::serialize::serialize_chunk;
use crate::stream_chunks::{ChunkKind, StreamChunk};

pub(super) struct RelaySource {
    pub(super) upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(super) parser: SseParser,
    pub(super) model: String,
    pub(super) include_usage: bool,
}

#[async_trait]
impl FrameSource<io::Error> for RelaySource {
    type Item = Bytes;

    async fn fill(&mut self, pending: &mut VecDeque<Bytes>) -> Result<bool, io::Error> {
        let events = match self.upstream.next().await {
            Some(Ok(chunk)) => self.parser.push(&chunk).map_err(io::Error::other)?,
            Some(Err(error)) => return Err(io::Error::other(error)),
            None => {
                pending.push_back(Bytes::from_static(b"data: [DONE]\n\n"));
                return Ok(true);
            }
        };
        let mut ended = false;
        for event in events {
            if event == b"[DONE]" {
                pending.push_back(Bytes::from_static(b"data: [DONE]\n\n"));
                ended = true;
                break;
            }
            if let Some(chunk) =
                frame(&event, &self.model, self.include_usage).map_err(io::Error::other)?
            {
                let text = serde_json::to_string(&chunk).map_err(io::Error::other)?;
                pending.push_back(Bytes::from(format!("data: {text}\n\n")));
            }
        }
        Ok(ended)
    }
}

// The typed delta rejects every key outside its seven, so a provider's other ones (provider_specific_fields included) leave the frame.
#[rustfmt::skip]
const TYPED_DELTA_KEYS: [&str; 7] = ["role", "content", "refusal", "tool_calls", "function_call", "reasoning_content", "thinking_blocks"];
fn frame(event: &[u8], model: &str, include_usage: bool) -> Result<Option<Chunk>, ChunkError> {
    let mut body: JsonObject = serde_json::from_slice(event)?;
    if let Some(Json::List(choices)) = body.get_mut("choices") {
        for choice in choices {
            let Json::Object(fields) = choice else {
                continue;
            };
            if let Some(Json::Object(delta)) = fields.get_mut("delta") {
                delta.retain(|name, _value| TYPED_DELTA_KEYS.contains(&name.as_str()));
            }
        }
    }
    Chunk::parse(&serde_json::to_vec(&body)?, model, include_usage)
}

// The text provider's chunks rebuilt as chat chunks; B5366's text wrapper is the reverse direction.
pub(super) struct TextSource {
    pub(super) stream: CompletionStream,
    pub(super) model: String,
    pub(super) include_usage: bool,
}

#[async_trait]
impl FrameSource<HttpError> for TextSource {
    type Item = Bytes;

    async fn fill(&mut self, pending: &mut VecDeque<Bytes>) -> Result<bool, HttpError> {
        text_frame(self, pending).await
    }
}

async fn text_frame(
    source: &mut TextSource,
    pending: &mut VecDeque<Bytes>,
) -> Result<bool, HttpError> {
    let Some(item) = source.stream.next().await else {
        pending.push_back(Bytes::from_static(b"data: [DONE]\n\n"));
        return Ok(true);
    };
    let chunk = item.map_err(|error| {
        // the client reads a broken event stream as a truncated answer, the way LiteLLM's closes
        tracing::warn!(message = %error, "the text provider stream failed");
        HttpError::Timeout
    })?;
    let Some(value) = chat_chunk(&chunk, &source.model, source.include_usage).map_err(|error| {
        tracing::warn!(message = %error, "the text chunk could not be written");
        HttpError::Timeout
    })?
    else {
        return Ok(false);
    };
    let text = serde_json::to_string(&value).map_err(|error| {
        tracing::warn!(message = %error, "the text chunk could not be written");
        HttpError::Timeout
    })?;
    pending.push_back(Bytes::from(format!("data: {text}\n\n")));
    Ok(false)
}

pub(super) fn relay_bytes(
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    request: &ChatRequest,
) -> impl futures_util::Stream<Item = Result<Bytes, io::Error>> + use<> {
    let source = RelaySource {
        upstream,
        parser: SseParser::default(),
        model: request.model.clone().unwrap_or_default(),
        include_usage: request
            .stream_options
            .as_ref()
            .is_some_and(|chosen| chosen.include_usage == Some(true)),
    };
    stream::unfold(Pump::new(source), next_frame)
}

pub(super) fn answered_result(
    executor: &ChatExecutor,
    mode: TextCallMode,
    answered: CompletionCallAnswer,
    request: &ChatRequest,
) -> Result<ChatResult, ChatFailure> {
    match (mode, answered) {
        (TextCallMode::Buffered { convert }, CompletionCallAnswer::Buffered(answer)) => {
            let created = i64::try_from((executor.clock)()).unwrap_or(i64::MAX);
            buffered_result(&answer, convert, request.model.as_deref(), created)
        }
        (TextCallMode::Streamed, CompletionCallAnswer::Streamed(answer)) => {
            let include_usage = request
                .stream_options
                .as_ref()
                .is_some_and(|chosen| chosen.include_usage == Some(true));
            let model = request.model.clone().unwrap_or_default();
            Ok(streamed_result(answer, model, include_usage))
        }
        _ => Err(ChatFailure::Mismatched),
    }
}

fn buffered_result(
    answer: &CompletionAnswer,
    convert: bool,
    asked: Option<&str>,
    created: i64,
) -> Result<ChatResult, ChatFailure> {
    let body = if convert {
        answer::chat_completion_body(&answer.response, created, asked)
    } else {
        answer::text_completion_body(&answer.response, asked)
    }
    .map_err(super::completion_failure)?;
    Ok(ChatResult::Completion(ChatCompletionAnswer {
        body,
        upstream_headers: HeaderMap::new(),
        upstream_time: answer.upstream_time,
    }))
}

pub(super) fn streamed_result(
    answer: CompletionStreamAnswer,
    model: String,
    include_usage: bool,
) -> ChatResult {
    let source = TextSource {
        stream: answer.stream,
        model,
        include_usage,
    };
    ChatResult::Stream(ChatStreamAnswer {
        body: stream::unfold(Pump::new(source), next_frame)
            .map(|item| item.map(|bytes| bytes.to_vec()))
            .boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: answer.upstream_time,
    })
}

// the adapter's answer in the shape the call asked for; the call rejects the other shape
pub(super) enum AnthropicAnswer {
    Reply(ChatCompletionAnswer),
    Stream(ChatStreamAnswer),
}

pub(super) fn anthropic_answer(
    result: OperationResult,
    upstream_headers: HeaderMap,
    upstream_time: Duration,
) -> Result<AnthropicAnswer, ChatFailure> {
    let OperationResult::Anthropic(shape) = result else {
        return Err(ChatFailure::Mismatched);
    };
    match shape {
        AnthropicResult::Reply(reply) => {
            let body = reply_body(&reply)?;
            Ok(AnthropicAnswer::Reply(ChatCompletionAnswer {
                body,
                upstream_headers,
                upstream_time,
            }))
        }
        AnthropicResult::Stream(frames) => Ok(AnthropicAnswer::Stream(ChatStreamAnswer {
            body: frames,
            upstream_headers,
            upstream_time,
        })),
    }
}

// The stream a chat call relays: the regional gateway's OpenAI frames or the provider's own body.
pub(super) fn relayed_stream(
    result: OperationResult,
) -> Result<BoxStream<'static, Result<Vec<u8>, HttpError>>, ChatFailure> {
    if let OperationResult::Regional(RegionalResult::Stream(frames)) = result {
        return Ok(frames);
    }
    // A vertex frame keeps its own source chain until here, where the relay renders the stream's abort.
    #[rustfmt::skip]
    if let OperationResult::VertexAi(VertexAiResult::Stream(frames)) = result { return Ok(frames.map(|frame| frame.map_err(|failure| { tracing::warn!(error = ?failure, "the vertex stream failed"); HttpError::Timeout })).boxed()); }
    let OperationResult::Stream(stream) = result else {
        return Err(ChatFailure::Mismatched);
    };
    Ok(stream.body_stream())
}

// LiteLLM's chat route dumps the ModelResponse with exclude_none and restores the nulls OpenAI still requires
fn reply_body(reply: &AnthropicReply) -> Result<Vec<u8>, ChatFailure> {
    let original: JsonObject = serde_json::to_value(reply)
        .and_then(serde_json::from_value::<JsonObject>)
        .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
    // ast-grep-ignore: no-long-names
    let body = model_dump_with_preserved_fields(model_dump(&original)?, &choice_objects(&original));
    serde_json::to_vec(&body).map_err(|source| ChatFailure::Route(ChatError::Encode { source }))
}

// the model's own null fields go, a null inside a dictionary entry stays
fn model_dump(body: &JsonObject) -> Result<JsonObject, ChatFailure> {
    let chunk = StreamChunk {
        body: body.clone(),
        kind: ChunkKind::ModelFull,
        hidden: JsonObject::new(),
    };
    serde_json::from_str(&serialize_chunk(&chunk))
        .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))
}

// the original choices line up by index, so a choice that is not an object still leaves an empty slot
fn choice_objects(body: &JsonObject) -> Vec<JsonObject> {
    let Some(Json::List(choices)) = body.get("choices") else {
        return Vec::new();
    };
    choices
        .iter()
        .map(|choice| match choice {
            Json::Object(fields) => fields.clone(),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                JsonObject::new()
            }
        })
        .collect()
}
