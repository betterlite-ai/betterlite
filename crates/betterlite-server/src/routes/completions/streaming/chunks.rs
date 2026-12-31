use std::{collections::VecDeque, io, sync::Arc, time::Duration};

use crate::server::chat_setup::provider_call::CallError;
use crate::server::error::{failure_envelope, internal_envelope, stream_error_envelope};
use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::operation::text_completion::TextCompletionFailure;
use betterlite_core::operation::text_stream::TextStreamAnswer;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_http::error::StreamReadError;
use betterlite_http::proxy::StreamResponse;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as ChatProvider};
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::{stream::SseParser, text_completion_stream::decode_chat_events};
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, frame};
use betterlite_provider::bedrock_dispatch::{BedrockChat, BedrockChatResult, gateway::frame_bytes};
use betterlite_provider::operation::OperationResult;
use betterlite_provider::provider::Provider as DispatchProvider;
pub(crate) use betterlite_provider::stream_frames::ProviderOrigin;
use betterlite_redact::secret::Redactor;
use betterlite_server_base::first_byte_sse::ProducedResponse;
use betterlite_server_management::messages_first_chunk::answer::first_chunk_answer;
use betterlite_server_management::shared_stream::{call::StreamAbort, sse::Emitted};
use futures_util::stream::{self, BoxStream, StreamExt as _, TryStreamExt as _};

use super::pump::{FrameSource, Pump, next_frame};

// which reader each upstream frame set goes through: the shared chat chunk reader, or the Anthropic adapter's own chunks
pub(crate) enum ChunkUsage {
    Direct(bool, Origin),
    Chat(bool),
    Anthropic,
}

pub(crate) struct ChatChunks {
    pub(crate) bytes: BoxStream<'static, Result<Vec<u8>, StreamReadError>>,
    pub(crate) parser: SseParser,
    pub(crate) model: String,
    pub(crate) usage: ChunkUsage,
}

pub(crate) fn frames_answer(
    chunks: ChatChunks,
    headers: HeaderMap,
    upstream_time: Duration,
    executor: Arc<ChatExecutor>,
) -> TextStreamAnswer {
    let redacted = RedactedChunks {
        chunks,
        executor,
        sent: false,
    };
    let pump: Pump<RedactedChunks, Json> = Pump::new(redacted);
    TextStreamAnswer {
        body: stream::unfold(pump, next_frame::<RedactedChunks, TextCompletionFailure>).boxed(),
        upstream_headers: headers,
        upstream_time,
    }
}

// Every answer carries the caller's startup executor, so a provider error is classified under its own redactor.
struct RedactedChunks {
    chunks: ChatChunks,
    executor: Arc<ChatExecutor>,
    sent: bool,
}

pub(crate) fn chat_stream_answer(
    upstream: StreamResponse,
    model: Option<&str>,
    include_usage: bool,
    time: Duration,
    executor: Arc<ChatExecutor>,
) -> TextStreamAnswer {
    let headers = upstream.response.headers().clone();
    let chunks = ChatChunks {
        bytes: upstream
            .body_stream()
            .map_err(StreamReadError::from)
            .boxed(),
        parser: SseParser::default(),
        model: model.unwrap_or_default().to_owned(),
        usage: ChunkUsage::Chat(include_usage),
    };
    frames_answer(chunks, headers, time, executor)
}

pub(crate) enum Origin {
    Bedrock,
    Provider(ProviderOrigin),
}

// The provider slug dispatch resolved picks the origin, so a custom_llm_provider override outranks the model prefix.
impl From<&ChatDeployment> for Origin {
    fn from(deployment: &ChatDeployment) -> Self {
        let composition = Arc::new(Composition::default());
        match DispatchProvider::from_deployment(deployment, &composition) {
            Ok(
                DispatchProvider::Bedrock(_)
                | DispatchProvider::BedrockChat(BedrockChat::Runtime | BedrockChat::Mantle),
            ) => Self::Bedrock,
            Ok(_) => Self::Provider(ProviderOrigin::new(DispatchProvider::slug(deployment))),
            // only a native text deployment streams with no chat adapter, and route_for sends an unprefixed one to text-completion-openai
            Err(_) => Self::Provider(ProviderOrigin::new(match &deployment.provider {
                ChatProvider::Unsupported { model } if !model.contains('/') => {
                    "text-completion-openai"
                }
                ChatProvider::Unsupported { .. } | ChatProvider::OpenAi { .. } => {
                    DispatchProvider::slug(deployment)
                }
            })),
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
        fallback: Option<&Redactor>,
        started: bool,
    ) -> Result<Self, serde_json::Error> {
        if bytes == b"[DONE]" {
            return Ok(Self::Chunk(bytes.to_vec()));
        }
        let mut chunk: JsonObject = serde_json::from_slice(bytes)?;
        let error = chunk.shift_remove("error");
        let Some(reported) = error.filter(|reported| !matches!(reported, Json::Null)) else {
            return serde_json::to_vec(&chunk).map(Self::Chunk);
        };
        // Only the typed Bedrock decoder has already classified and sanitized this frame.
        let Origin::Provider(provider) = origin else {
            return Ok(Self::Failed(bytes.to_vec()));
        };
        let Some(redactor) = fallback else {
            return serde_json::to_vec(&internal_envelope()).map(Self::Failed);
        };
        let slug = provider.slug.as_str();
        let envelope = stream_error_envelope(slug, model, &reported, redactor, started);
        serde_json::to_vec(&envelope).map(Self::Failed)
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
impl FrameSource<TextCompletionFailure> for RedactedChunks {
    type Item = Json;

    async fn fill(&mut self, pending: &mut VecDeque<Json>) -> Result<bool, TextCompletionFailure> {
        let classifier = Some((self.executor.as_ref(), self.sent));
        let ended = self.chunks.fill_with(pending, classifier).await;
        self.sent |= !pending.is_empty();
        ended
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
            bytes: bytes.map_err(StreamReadError::from).boxed(),
            parser: SseParser::default(),
            model,
            usage: ChunkUsage::Direct(usage, origin),
        })
    }

    pub(super) async fn fill_with(
        &mut self,
        pending: &mut VecDeque<Json>,
        fallback: Option<(&ChatExecutor, bool)>,
    ) -> Result<bool, TextCompletionFailure> {
        let redact = fallback.map(|(caller, _)| &caller.redactor);
        let sent = fallback.is_some_and(|(_, sent)| sent);
        let (origin, redactor) = match &self.usage {
            ChunkUsage::Chat(_) => (&Origin::Provider(ProviderOrigin::new("openai")), redact),
            ChunkUsage::Anthropic => (&Origin::Provider(ProviderOrigin::new("anthropic")), redact),
            ChunkUsage::Direct(_, source) => (source, redact),
        };
        let (events, ended) = match self.bytes.next().await {
            Some(Ok(bytes)) => (self.parser.push(&bytes), false),
            // before any content a provider failure still aborts the answer as the route's 500
            Some(Err(StreamReadError::Provider(failure))) if sent => {
                let envelope = failure_envelope(&failure, &self.model, origin, redactor)
                    .and_then(|text| serde_json::from_str(&text))
                    .map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
                pending.push_back(envelope);
                return Ok(true);
            }
            Some(Err(error)) => return Err(TextCompletionFailure::internal(&error.to_string())),
            None => (Ok(self.parser.finish()), true),
        };
        let parsed =
            events.map_err(|source| TextCompletionFailure::internal(&source.to_string()))?;
        for event in parsed {
            let started = sent || !pending.is_empty();
            match Event::decode(&event, &self.model, origin, redactor, started)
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
                    && let Some(chunk) = frame(&bytes, &self.model, usage, UsageMode::Grafted)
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
