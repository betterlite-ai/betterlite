use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::server::error::{FirstEvent, projected_error};
use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_core::operation::text_completion::TextCompletionFailure;
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_error::envelope::ErrorResponse;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_http::proxy::{limits::ReadError, transport_error::TransportError};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_stream::decode_chat_events;
use betterlite_provider::bedrock_dispatch::gateway::stream_error;
use betterlite_provider::bedrock_dispatch::{BedrockChatResult, Frames, StreamIssue};
use betterlite_provider::operation::{OperationError, OperationResult};
use futures_util::stream::{self, BoxStream, StreamExt as _};
use serde::{Deserialize, de::IgnoredAny};

use super::pump::{FrameSource, Pump, next_frame};
use crate::server::chat_setup::provider_call::{CallError, chat_error};

// which reader each upstream frame set goes through: the shared chat chunk reader, or the Anthropic adapter's own chunks
#[derive(Clone, Copy)]
pub(crate) enum ChunkUsage {
    Chat(bool),
    Bedrock(bool),
    Anthropic,
}

pub(crate) struct ChatChunks {
    pub(crate) bytes: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    pub(crate) parser: SseParser,
    pub(crate) model: String,
    pub(crate) usage: ChunkUsage,
}

pub(crate) fn frames_answer(
    chunks: ChatChunks,
    headers: HeaderMap,
    upstream_time: Duration,
) -> TextStreamAnswer {
    let pump: Pump<ChatChunks, Json> = Pump::new(chunks);
    TextStreamAnswer {
        body: stream::unfold(pump, next_frame::<ChatChunks, TextCompletionFailure>).boxed(),
        upstream_headers: headers,
        upstream_time,
    }
}

pub(crate) fn chat_stream_answer(
    upstream: StreamResponse,
    model: Option<&str>,
    include_usage: bool,
    time: Duration,
) -> TextStreamAnswer {
    let headers = upstream.response.headers().clone();
    let chunks = ChatChunks {
        bytes: upstream.body_stream(),
        parser: SseParser::default(),
        model: model.unwrap_or_default().to_owned(),
        usage: ChunkUsage::Chat(include_usage),
    };
    frames_answer(chunks, headers, time)
}

#[derive(Deserialize)]
struct Envelope {
    error: Option<ProviderError>,
    // Provider-specific fields are left to the route's existing chunk decoder.
    #[serde(flatten)]
    chunk: JsonObject,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ProviderError {
    Fields {
        message: Option<String>,
        code: Option<Code>,
        #[serde(rename = "type")]
        kind: Option<String>,
    },
    Text(String),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Code {
    Number(u16),
    Text(String),
}

pub(crate) enum Event {
    Chunk(Vec<u8>),
    Failed(ErrorResponse),
}

impl Event {
    pub(crate) fn decode(
        bytes: &[u8],
        model: &str,
        projected: bool,
    ) -> Result<Self, serde_json::Error> {
        if bytes == b"[DONE]" {
            return Ok(Self::Chunk(bytes.to_vec()));
        }
        let Envelope { error, chunk } = serde_json::from_slice(bytes)?;
        let (message, code, kind) = match error {
            None => return serde_json::to_vec(&chunk).map(Self::Chunk),
            Some(ProviderError::Fields {
                message,
                code,
                kind,
            }) => (message.unwrap_or_default(), code, kind),
            Some(ProviderError::Text(text)) => (text, None, None),
            Some(ProviderError::Other(_)) => (String::new(), None, None),
        };
        let status = match code {
            Some(Code::Number(number)) => Some(number),
            Some(Code::Text(text)) => text.parse().ok(),
            None => None,
        }
        .filter(|value| (400..600).contains(value))
        .unwrap_or(500);
        let body = if projected {
            projected_error(status, kind)
        } else {
            stream_error("amazon_nova", model, status, &message).body
        };
        Ok(Self::Failed(body))
    }
}

pub(crate) fn bedrock_bytes(frames: Frames) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
    frames
        .map(|frame| match frame {
            Ok(bytes) => Ok(bytes),
            Err(StreamIssue::Read(error)) => Err(error),
            Err(StreamIssue::Failure(failure)) => {
                let text = serde_json::to_string(&failure.body).unwrap_or_default();
                Ok(format!("data: {text}\n\n").into_bytes())
            }
        })
        .boxed()
}

fn read_failure(error: HttpError) -> CallError<ChatError> {
    match error {
        HttpError::Timeout => CallError::Route(ChatError::Timeout),
        HttpError::Request(source) => chat_error(OperationError::from(TransportError::reading(
            ReadError::Failed(source),
        ))),
        other @ (HttpError::TooLarge { .. }
        | HttpError::Client(_)
        | HttpError::Required { .. }
        | HttpError::DotSegment { .. }
        | HttpError::InvalidProxyUrl { .. }
        | HttpError::UnsupportedProxyScheme { .. }) => CallError::Route(ChatError::Http {
            source: TransportError::Rejected(other),
        }),
    }
}

// LiteLLM's create_response answers a stream whose first frame is an error as JSON with that frame's mapped status.
#[rustfmt::skip]
pub(super) async fn committed(result: OperationResult, started: Instant, upstream: &HeaderMap) -> Result<OperationResult, CallError<ChatError>> {
    let OperationResult::BedrockChat(BedrockChatResult::Stream(mut frames)) = result else {
        return Ok(result);
    };
    let first = match frames.next().await {
        Some(Err(StreamIssue::Read(error))) => return Err(read_failure(error)),
        Some(Err(StreamIssue::Failure(failure))) => {
            let headers = upstream.clone();
            let event = FirstEvent { upstream_time:started.elapsed(), error:failure.body.error };
            let body = serde_json::to_vec(&event).map_err(|source| CallError::Route(ChatError::Encode { source }))?;
            return Err(CallError::Route(ChatError::Provider { response: Box::new(UpstreamResponse { status:failure.status, headers, body }) }));
        }
        other => other,
    };
    let chained = stream::iter(first).chain(frames).boxed();
    let passed = OperationResult::BedrockChat(BedrockChatResult::Stream(chained));
    Ok(passed)
}

#[async_trait]
impl FrameSource<TextCompletionFailure> for ChatChunks {
    type Item = Json;

    async fn fill(&mut self, pending: &mut VecDeque<Json>) -> Result<bool, TextCompletionFailure> {
        let (events, ended) = match self.bytes.next().await {
            Some(Ok(bytes)) => (self.parser.push(&bytes), false),
            Some(Err(error)) => return Err(TextCompletionFailure::internal(&error.to_string())),
            None => (Ok(self.parser.finish()), true),
        };
        let parsed =
            events.map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
        for event in parsed {
            let projected = matches!(self.usage, ChunkUsage::Bedrock(_));
            let sanitized = match Event::decode(&event, &self.model, projected)
                .map_err(|error| TextCompletionFailure::internal(&error.to_string()))?
            {
                Event::Failed(error) => {
                    let body = serde_json::to_vec(&error)
                        .and_then(|bytes| serde_json::from_slice(&bytes))
                        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
                    pending.push_back(body);
                    return Ok(true);
                }
                Event::Chunk(bytes) => bytes,
            };
            match self.usage {
                ChunkUsage::Chat(usage) | ChunkUsage::Bedrock(usage) => pending.extend(
                    decode_chat_events(&[sanitized], &self.model, usage)
                        .map_err(|error| TextCompletionFailure::internal(&error.to_string()))?,
                ),
                ChunkUsage::Anthropic => pending.push_back(chunk_frame(&sanitized, &self.model)?),
            }
        }
        Ok(ended)
    }
}

// The adapter's own chunks are already the text wrapper's chunks: its usage keeps Anthropic's cache breakdown, no [DONE].
fn chunk_frame(event: &[u8], model: &str) -> Result<Json, TextCompletionFailure> {
    let mut frame: Json = serde_json::from_slice(event)
        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
    if let (Json::Object(fields), false) = (&mut frame, model.is_empty()) {
        fields.insert(String::from("model"), Json::Text(model.to_owned()));
    }
    Ok(frame)
}
