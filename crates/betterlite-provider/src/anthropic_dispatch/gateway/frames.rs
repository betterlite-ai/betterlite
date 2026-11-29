use betterlite_anthropic::anthropic_http_stream::completion::WrappedStream;
use betterlite_anthropic::anthropic_http_stream::error::StreamFailure;
use betterlite_anthropic::stream_decode::DecodedChunk;
use betterlite_anthropic::stream_decode::error::DecodeError;
use betterlite_anthropic::stream_events::chunk::StreamEventChunk;
use betterlite_http::error::HttpError;
use betterlite_openai::chat::ChatRequest;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::stream_chunk_shaping::records::JsonValue as StreamJson;
use betterlite_tokenizer::engine::error::EngineError;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::anthropic_dispatch::native::Counter;
use crate::stream_frames;

// The Anthropic frames writer: the shared wrapper loop over the chunks its own decoder emits.
pub(crate) fn frames(
    wrapped: WrappedStream<StreamFailure, Counter>,
    request: &ChatRequest,
    model: &str,
) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
    let chunks = wrapped.completion_stream.map(|item| match item {
        Ok(decoded) => mapped(decoded),
        Err(error) => Err(FrameError::Decode(error)),
    });
    stream_frames::frames(chunks, "anthropic", request, model)
}

fn mapped(decoded: DecodedChunk) -> Result<ProviderChunk, FrameError> {
    match decoded {
        DecodedChunk::Event(event) => Ok(ProviderChunk::Json(Box::new(event_json(&event)?))),
        DecodedChunk::Generic(chunk) => Ok(ProviderChunk::Generic(chunk)),
    }
}

// The event is LiteLLM's ModelResponseStream dump; a null model would fail the shared chunk reader.
fn event_json(event: &StreamEventChunk) -> Result<StreamJson, FrameError> {
    let serialized = serde_json::to_value(event).map_err(FrameError::Json)?;
    let mut value: StreamJson = serde_json::from_value(serialized).map_err(FrameError::Json)?;
    if let StreamJson::Object(fields) = &mut value
        && fields
            .get("model")
            .is_none_or(|model| matches!(model, StreamJson::Null))
    {
        fields.insert(String::from("model"), StreamJson::String(String::new()));
    }
    Ok(value)
}

#[derive(Debug, thiserror::Error)]
enum FrameError {
    #[error(transparent)]
    Decode(#[from] DecodeError<StreamFailure, EngineError>),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
