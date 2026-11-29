use betterlite_anthropic::stream_events::StreamEventConverter;
use betterlite_anthropic::stream_events::chunk::StreamEventChunk;
use betterlite_anthropic::stream_events::error::StreamEventError;
use betterlite_anthropic::stream_state::state::{
    StreamOptions as EventOptions, StreamState, UuidV4,
};
use betterlite_models::decisions::Json;
use betterlite_streaming::collected_assembly::CollectedAssemblyError;
use betterlite_streaming::collected_assembly::assemble_collected;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::records::JsonValue;
use betterlite_streaming::streamed_response_assembly::records::{Choice, Chunk, TextField};
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_vertex::gemini_response_parts::projection::CallMode;
use betterlite_vertex::gemini_stream::chunk::{Choice as StreamItem, StreamChunk};
use betterlite_vertex::gemini_stream::error::StreamError;
use betterlite_vertex::gemini_stream::{GeminiStreamDecoder, StreamOptions as GeminiOptions};
use http::HeaderMap;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub(crate) enum CollectedStreamError {
    #[error("the collected Gemini chunk could not be decoded: {source}")]
    Decode {
        #[from]
        source: StreamError,
    },
    #[error("the collected Anthropic event could not be decoded: {source}")]
    Events {
        #[from]
        source: StreamEventError<EngineError>,
    },
    #[error("the collected chunk could not be projected: {0}")]
    Projection(#[from] serde_json::Error),
    #[error("the collected chunks could not be assembled: {source}")]
    Assemble {
        #[from]
        source: CollectedAssemblyError,
    },
    #[error("the bundled cl100k tokenizer could not be built")]
    Tokenizer,
}

// One fresh decoder per call, one push per line and no finish: what is still open at the end is lost.
pub(crate) fn gemini_chunks(
    lines: &[String],
    now: i64,
) -> Result<Vec<Chunk>, CollectedStreamError> {
    let options = GeminiOptions {
        now,
        call_mode: CallMode::Tools,
    };
    let mut decoder = GeminiStreamDecoder::new(options, &HeaderMap::new(), Box::new(Uuid::new_v4));
    let mut chunks = Vec::with_capacity(lines.len());
    for line in lines {
        let Some(chunk) = decoder.push(line.as_bytes())? else {
            continue;
        };
        chunks.push(gemini_chunk(chunk)?);
    }
    Ok(chunks)
}

// The served model stays absent when the stream carries no modelVersion, like the SDK chunk LiteLLM sends on.
fn gemini_chunk(chunk: StreamChunk) -> Result<Chunk, CollectedStreamError> {
    let mut choices = Vec::with_capacity(chunk.choices.len());
    for item in chunk.choices {
        choices.push(match item {
            StreamItem::Projected(projected) => serde_json::from_value(
                serde_json::to_value(projected.as_ref()).map_err(CollectedStreamError::from)?,
            )?,
            StreamItem::EmptyDelta { index } => Choice {
                index: Some(index),
                finish_reason: None,
                logprobs: None,
                delta: None,
                text: TextField::Absent,
            },
        });
    }
    Ok(Chunk {
        hidden_params: None,
        id: Some(chunk.id),
        object: Some("chat.completion.chunk".to_owned()),
        created: Some(chunk.created),
        model: chunk.model,
        system_fingerprint: None,
        service_tier: chunk.service_tier,
        usage: chunk
            .usage
            .as_ref()
            .map(|usage| -> Result<JsonValue, CollectedStreamError> {
                let value = serde_json::to_value(super::reply::usage_json(usage))?;
                serde_json::from_value(value).map_err(CollectedStreamError::from)
            })
            .transpose()?,
        choices,
    })
}

// LiteLLM hands stream_chunk_builder the SDK chunks, so one Anthropic event becomes one OpenAI chunk.
pub(crate) fn event_chunk(
    chunk: &StreamEventChunk,
    now: i64,
) -> Result<Chunk, CollectedStreamError> {
    let choices = serde_json::to_value(&chunk.choices)?;
    Ok(Chunk {
        hidden_params: None,
        id: Some(chunk.id.clone()),
        object: Some("chat.completion.chunk".to_owned()),
        created: Some(now),
        model: chunk.model.clone(),
        system_fingerprint: None,
        service_tier: None,
        usage: chunk
            .usage
            .as_ref()
            .map(|usage| serde_json::from_value(serde_json::to_value(usage)?))
            .transpose()?,
        choices: serde_json::from_value(choices)?,
    })
}

// LiteLLM builds the logged response with no logging object, and its token_counter counts the assembled text.
pub(crate) fn complete_response(
    mut chunks: Vec<Chunk>,
    model: &str,
    now: i64,
    counter: Option<&CollectedCounter>,
) -> Result<Option<Json>, CollectedStreamError> {
    if chunks.is_empty() {
        return Ok(None);
    }
    let tokenizer = counter.ok_or(CollectedStreamError::Tokenizer)?;
    // B2227 needs a model on the first chunk; LiteLLM's builder accepts a stream without one and logs no model at all.
    let named = chunks.iter().any(|chunk| chunk.model.is_some());
    // LiteLLM reads the first chunk's model and takes a later one only when it differs, so a later missing model stays unset.
    if let Some(first) = chunks.first_mut()
        && first.model.is_none()
    {
        first.model = Some(model.to_owned());
    }
    let built = assemble_collected(&chunks, tokenizer, now)?;
    let Some(response) = built else {
        return Ok(None);
    };
    let mut body: Json = serde_json::from_value(serde_json::to_value(&response)?)?;
    if !named && let Json::Object(fields) = &mut body {
        fields.insert("model".to_owned(), Json::Null);
    }
    Ok(Some(body))
}

// The Anthropic per-stream state is public in full and starts from its defaults.
pub(crate) fn event_converter(
    counter: &CollectedCounter,
) -> StreamEventConverter<CollectedCounter> {
    StreamEventConverter {
        state: StreamState::new(EventOptions::default(), &UuidV4),
        counter: counter.clone(),
        json_could_close: false,
    }
}
