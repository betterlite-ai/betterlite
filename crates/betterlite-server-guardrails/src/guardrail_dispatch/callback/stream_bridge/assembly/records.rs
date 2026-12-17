use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_anthropic::stream_events::StreamEventConverter;
use betterlite_anthropic::stream_events::chunk::StreamEventChunk;
use betterlite_anthropic::stream_state::state::{StreamOptions, StreamState};
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_guardrails::anthropic_sse::assemble_anthropic_sse_stream::{
    SseAssembler, assemble_anthropic_sse_stream as assemble_sse,
};
use betterlite_guardrails::anthropic_sse::error::AnthropicSseError;
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::presidio_response::wire::ChatModelResponse;
use betterlite_logging::verbose_hooks::VerboseHooks;
use betterlite_models::decisions::Json;
use betterlite_redact::structured::Payload;
use betterlite_streaming::collected_assembly::silent::{SilentConsole, SilentLogger};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use betterlite_streaming::streamed_response_assembly::{
    AssemblyError as StreamingAssemblyError, Request, stream_chunk_builder,
};
use betterlite_tokenizer::count::request::Message;
use serde::Serialize;
use serde_json::value::RawValue;
use thiserror::Error;

use super::super::bridge::NO_COSTS;
use crate::guardrail_dispatch::ports::StreamParts;

#[derive(Debug, Error)]
pub(in crate::guardrail_dispatch::callback::stream_bridge) enum AssemblyFailure {
    #[error("a stream chunk could not be read: {source}")]
    Chunk {
        #[source]
        source: serde_json::Error,
    },
    #[error("the request messages could not be read: {source}")]
    Messages {
        #[source]
        source: serde_json::Error,
    },
    #[error("the streamed response could not be assembled: {0}")]
    Builder(#[from] StreamingAssemblyError),
    #[error("the assembled response could not be serialized: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the assembled response could not be decoded: {source}")]
    Decode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the assembled response is not a JSON object")]
    Shape,
    #[error("the response could not be read as a chat record: {source}")]
    Record {
        #[source]
        source: serde_json::Error,
    },
    #[error("the Anthropic SSE stream could not be converted: {0}")]
    Sse(#[from] AnthropicSseError),
}

#[derive(Serialize)]
struct ChunkEnvelope<'chunk> {
    object: &'static str,
    created: i64,
    #[serde(flatten)]
    chunk: &'chunk StreamEventChunk,
}

struct SseRecordAssembler {
    parts: Arc<StreamParts>,
    now: i64,
    slot: Arc<Mutex<Option<String>>>,
}

impl SseAssembler for SseRecordAssembler {
    fn assemble(
        &self,
        sse_stream: &str,
        _model: &str,
    ) -> impl Future<Output = Option<ResponseRecord>> + Send {
        let events = parsed_sse_events(sse_stream);
        let parts = Arc::clone(&self.parts);
        let now = self.now;
        let slot = Arc::clone(&self.slot);
        async move { record_from_events(&events, parts.as_ref(), now, slot.as_ref()).await }
    }
}

fn parse_chunks(chunks: &[Box<RawValue>]) -> Result<Vec<Chunk>, AssemblyFailure> {
    let mut parsed = Vec::with_capacity(chunks.len());
    for raw in chunks {
        let chunk = serde_json::from_str::<Chunk>(raw.get())
            .map_err(|source| AssemblyFailure::Chunk { source })?;
        parsed.push(chunk);
    }
    Ok(parsed)
}

fn parse_messages(messages: Option<&RawValue>) -> Result<Option<Vec<Message>>, AssemblyFailure> {
    let Some(raw) = messages else {
        return Ok(None);
    };
    if raw.get().trim() == "null" {
        return Ok(None);
    }
    let parsed = serde_json::from_str::<Vec<Message>>(raw.get())
        .map_err(|source| AssemblyFailure::Messages { source })?;
    Ok(Some(parsed))
}

fn chat_request<'request>(
    chunks: &'request [Chunk],
    messages: Option<&'request [Message]>,
    parts: &'request StreamParts,
    now: i64,
) -> Request<'request> {
    Request {
        chunks: Some(chunks),
        messages,
        count_prompt_tokens: None,
        logging: None,
        costs: &NO_COSTS,
        counter: &parts.counter,
        metadata: None,
        now,
    }
}

async fn build_chat(
    chunks: &[Chunk],
    messages: Option<&[Message]>,
    parts: &StreamParts,
    now: i64,
) -> Result<Option<Box<ChatResponse>>, StreamingAssemblyError> {
    let request = chat_request(chunks, messages, parts, now);
    let hooks = VerboseHooks {
        logger: SilentLogger,
        console: SilentConsole,
        set_verbose: Payload::Bool(false),
        redactor: Arc::clone(&parts.redactor),
    };
    let response = stream_chunk_builder(&request, &hooks).await?;
    Ok(match response {
        Some(Response::Chat(chat)) => Some(chat),
        Some(Response::Text(_)) | None => None,
    })
}

pub(super) async fn chunk_response(
    chunks: &[Box<RawValue>],
    messages: Option<&RawValue>,
    parts: &StreamParts,
    now: i64,
) -> Result<Option<ChatModelResponse>, AssemblyFailure> {
    if chunks.is_empty() {
        return Ok(None);
    }
    let parsed_chunks = parse_chunks(chunks)?;
    let parsed_messages = parse_messages(messages)?;
    let Some(chat) = build_chat(&parsed_chunks, parsed_messages.as_deref(), parts, now).await?
    else {
        return Ok(None);
    };
    let encoded = serde_json::to_string(chat.as_ref())
        .map_err(|source| AssemblyFailure::Encode { source })?;
    let decoded = serde_json::from_str::<ChatModelResponse>(&encoded)
        .map_err(|source| AssemblyFailure::Decode { source })?;
    Ok(Some(decoded))
}

pub(super) fn converted_chunks(
    events: &[Json],
    parts: &StreamParts,
    now: i64,
) -> Option<Vec<Chunk>> {
    let mut converter = StreamEventConverter {
        state: StreamState::new(StreamOptions::default(), parts.ids.as_ref()),
        counter: parts.counter.clone(),
        json_could_close: false,
    };
    let mut chunks = Vec::with_capacity(events.len());
    for event in events {
        let parsed = converter.chunk_parser(event).ok()?;
        let envelope = ChunkEnvelope {
            object: "chat.completion.chunk",
            created: now,
            chunk: &parsed,
        };
        let encoded = serde_json::to_string(&envelope).ok()?;
        let chunk = serde_json::from_str::<Chunk>(&encoded).ok()?;
        chunks.push(chunk);
    }
    if chunks.is_empty() {
        return None;
    }
    Some(chunks)
}

async fn record_from_events(
    events: &[Json],
    parts: &StreamParts,
    now: i64,
    slot: &Mutex<Option<String>>,
) -> Option<ResponseRecord> {
    let chunks = converted_chunks(events, parts, now)?;
    let Ok(Some(chat)) = build_chat(&chunks, None, parts, now).await else {
        return None;
    };
    let encoded = serde_json::to_string(chat.as_ref()).ok()?;
    let record = serde_json::from_str::<ResponseRecord>(&encoded).ok()?;
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(encoded);
    Some(record)
}

pub(super) async fn anthropic_response(
    chunks: &[Vec<u8>],
    parts: Arc<StreamParts>,
    now: i64,
) -> Option<ChatModelResponse> {
    let slot = Arc::new(Mutex::new(None));
    let assembler = SseRecordAssembler {
        parts,
        now,
        slot: Arc::clone(&slot),
    };
    let items: Vec<StreamItem> = chunks.iter().cloned().map(StreamItem::Bytes).collect();
    let record = assemble_sse(&items, &assembler, true).await?;
    let encoded = {
        let mut stored = slot.lock().unwrap_or_else(PoisonError::into_inner);
        stored.take()?
    };
    let mut response = serde_json::from_str::<ChatModelResponse>(&encoded).ok()?;
    let id = RawValue::from_string(serde_json::to_string(&record.id).ok()?).ok()?;
    response.extra.insert("id".to_owned(), id);
    let model = RawValue::from_string(serde_json::to_string(&record.model).ok()?).ok()?;
    response.extra.insert("model".to_owned(), model);
    Some(response)
}
