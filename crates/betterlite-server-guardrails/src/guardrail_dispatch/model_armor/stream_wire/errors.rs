use betterlite_bedrock::guardrail_hooks::errors::detail_message;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::model_armor::streams::chunk::Chunk;
use betterlite_core::guardrails::model_armor::streams::errors::HttpError;
use betterlite_guardrails::anthropic_sse::error_frames::anthropic_sse_error_frames;
use betterlite_openai::api::responses_event_records::records::KnownResponseEvent;

use super::StreamFailure;
use crate::guardrails::responses_translation::block_events::build_stream_error_items;

pub(super) fn anthropic_frames(message: &str) -> Result<Vec<Chunk>, StreamFailure> {
    let frames = anthropic_sse_error_frames(message).map_err(StreamFailure::Anthropic)?;
    Ok(frames.into_iter().map(Chunk::Bytes).collect())
}

pub(super) fn responses_items(error: &HttpError) -> Option<Vec<Chunk>> {
    let message = detail_message(&error.detail);
    let mut chunks = Vec::new();
    for item in build_stream_error_items(error.status, &message, None) {
        let event = KnownResponseEvent::Error(item);
        let encoded = serde_json::to_string(&event).ok()?;
        let value: GuardrailValue = serde_json::from_str(&encoded).ok()?;
        chunks.push(Chunk::Json(value));
    }
    (!chunks.is_empty()).then_some(chunks)
}
