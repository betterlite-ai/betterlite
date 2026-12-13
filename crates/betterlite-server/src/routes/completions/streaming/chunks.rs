use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use crate::server::chat_setup::provider_call::CallError;
use crate::server::error::stream_error_envelope;
use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::{
    body::{Body, Bytes},
    response::{IntoResponse as _, Response},
};
use betterlite_core::operation::text_completion::TextCompletionFailure;
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::StreamResponse;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_stream::decode_chat_events;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::bedrock_dispatch::BedrockChat;
use betterlite_provider::bedrock_dispatch::BedrockChatResult;
use betterlite_provider::bedrock_dispatch::frames::projection::{bedrock_frame, projected};
use betterlite_provider::bedrock_dispatch::gateway::frame_bytes;
use betterlite_provider::operation::OperationResult;
use betterlite_provider::provider::Provider as DispatchProvider;
use betterlite_server_base::first_byte_sse::ProducedResponse;
use betterlite_server_management::{
    messages_first_chunk::answer::first_chunk_answer,
    shared_stream::{call::StreamAbort, sse::Emitted},
};
use futures_util::stream::{self, BoxStream, StreamExt as _};

use super::pump::{FrameSource, Pump, next_frame};

// which reader each upstream frame set goes through: the shared chat chunk reader, or the Anthropic adapter's own chunks
pub(crate) enum ChunkUsage {
    Direct(bool, Origin),
    Chat(bool),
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

pub(crate) enum Origin {
    Bedrock,
    Provider(String),
}

// The provider dispatch resolved picks the origin, so a custom_llm_provider override outranks the model prefix.
impl From<&ChatDeployment> for Origin {
    fn from(deployment: &ChatDeployment) -> Self {
        let composition = Arc::new(Composition::default());
        match DispatchProvider::from_deployment(deployment, &composition).ok() {
            Some(
                DispatchProvider::Bedrock(_)
                | DispatchProvider::BedrockChat(BedrockChat::Runtime | BedrockChat::Mantle),
            ) => Self::Bedrock,
            Some(provider) => Self::Provider(provider.name().to_owned()),
            // an unresolved slug failed at prepare, so no provider stream reaches a renderer
            None => Self::Provider(String::new()),
        }
    }
}

pub(crate) enum Event {
    Chunk(Vec<u8>),
    Failed(Vec<u8>),
}

impl Event {
    pub(crate) fn decode(
        bytes: &[u8],
        model: &str,
        origin: &Origin,
    ) -> Result<Self, serde_json::Error> {
        if bytes == b"[DONE]" {
            return Ok(Self::Chunk(bytes.to_vec()));
        }
        let mut chunk: JsonObject = serde_json::from_slice(bytes)?;
        let Some(reported) = chunk.shift_remove("error") else {
            return serde_json::to_vec(&chunk).map(Self::Chunk);
        };
        if matches!(reported, Json::Null) {
            return serde_json::to_vec(&chunk).map(Self::Chunk);
        }
        // Only the typed Bedrock decoder has already classified and sanitized this frame.
        let Origin::Provider(provider) = origin else {
            return Ok(Self::Failed(bytes.to_vec()));
        };
        serde_json::to_vec(&stream_error_envelope(provider, model, &reported)).map(Self::Failed)
    }
}

pub(crate) async fn first_answer(
    body: BoxStream<'static, Result<Bytes, io::Error>>,
    resolved: &HeaderMap,
    include_call_id: bool,
) -> Response {
    let mut headers = HeaderMap::new();
    for (name, value) in resolved {
        if !is_unsafe_header_name(name.as_str()) {
            headers.append(name.clone(), value.clone());
        }
    }
    let frames = body
        .map(|item| {
            item.map(Emitted::Frame).map_err(|error| {
                tracing::warn!(kind = ?error.kind(), "the completion stream failed");
                StreamAbort {
                    status: 500,
                    detail: String::from("the provider failed while streaming"),
                }
            })
        })
        .boxed();
    // first_chunk_answer adds the buffering headers on its streaming branch only, so a JSON error keeps the resolved set.
    match first_chunk_answer(frames, headers, None, include_call_id).await {
        ProducedResponse::Plain(response) => response,
        ProducedResponse::Streaming(streamed) => (
            streamed.status,
            streamed.headers,
            Body::from_stream(streamed.body),
        )
            .into_response(),
    }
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
        let origin = match &self.usage {
            ChunkUsage::Chat(_) => &Origin::Provider(String::from("openai")),
            ChunkUsage::Anthropic => &Origin::Provider(String::from("anthropic")),
            ChunkUsage::Direct(_, source) => source,
        };
        for event in parsed {
            match Event::decode(&event, &self.model, origin)
                .map_err(|error| TextCompletionFailure::internal(&error.to_string()))?
            {
                Event::Failed(bytes) => {
                    let body = serde_json::from_slice(&bytes)
                        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
                    pending.push_back(body);
                    return Ok(true);
                }
                Event::Chunk(bytes) => self.append(bytes, pending)?,
            }
        }
        Ok(ended)
    }
}

impl ChatChunks {
    pub(super) fn new(
        result: OperationResult,
        deployment: &ChatDeployment,
        model: String,
        usage: bool,
    ) -> Result<Self, CallError<ChatError>> {
        let (bytes, origin) =
            if let OperationResult::BedrockChat(BedrockChatResult::Stream(frames)) = result {
                (frame_bytes(frames), Origin::Bedrock)
            } else if let OperationResult::Stream(stream) = result {
                (stream.body_stream(), Origin::from(deployment))
            } else {
                return Err(CallError::Mismatched);
            };
        Ok(Self {
            bytes,
            parser: SseParser::default(),
            model,
            usage: ChunkUsage::Direct(usage, origin),
        })
    }

    fn append(
        &self,
        bytes: Vec<u8>,
        pending: &mut VecDeque<Json>,
    ) -> Result<(), TextCompletionFailure> {
        match self.usage {
            ChunkUsage::Chat(usage) | ChunkUsage::Direct(usage, Origin::Provider(_)) => pending
                .extend(
                    decode_chat_events(&[bytes], &self.model, usage)
                        .map_err(|error| TextCompletionFailure::internal(&error.to_string()))?,
                ),
            ChunkUsage::Direct(usage, Origin::Bedrock) => {
                if bytes != b"[DONE]"
                    && let Some(chunk) = bedrock_frame(&bytes, &self.model, usage)
                        .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?
                {
                    pending.push_back(chunk);
                }
            }
            ChunkUsage::Anthropic => pending.push_back(chunk_frame(&bytes, &self.model)?),
        }
        Ok(())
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

// One relayed event as the chunk the client parses; the two origins differ only in how the usage object is read.
pub(crate) fn client_frame(
    event: &[u8],
    model: &str,
    include_usage: bool,
    origin: &Origin,
) -> Result<Option<Json>, io::Error> {
    match origin {
        Origin::Bedrock => bedrock_frame(event, model, include_usage),
        Origin::Provider(_) => {
            projected(event, model, include_usage).map(|frame| frame.map(Json::Object))
        }
    }
    .map_err(io::Error::other)
}
