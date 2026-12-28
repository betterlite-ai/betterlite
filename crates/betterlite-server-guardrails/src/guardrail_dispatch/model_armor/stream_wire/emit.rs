use betterlite_bedrock::guardrail_hooks::chunks::StreamChunk;
use betterlite_bedrock::guardrail_hooks::response::chat_chunk;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::guardrails::model_armor::streams::chunk::Chunk;
use betterlite_core::guardrails::model_armor::streams::surface::Surface;
use betterlite_guardrails::anthropic_sse::sse_chunks_from_response::sse_chunks_from_response;

use super::StreamFailure;

pub(super) fn emit_sanitized(
    surface: Surface,
    body: &GuardrailValue,
) -> Result<Vec<Chunk>, StreamFailure> {
    match surface {
        Surface::AnthropicMessages => anthropic_chunks(body),
        Surface::ChatCompletions | Surface::Responses | Surface::OpaqueSse => chat_chunks(body),
    }
}

fn anthropic_chunks(body: &GuardrailValue) -> Result<Vec<Chunk>, StreamFailure> {
    let encoded = serde_json::to_string(body).map_err(|source| StreamFailure::Json { source })?;
    let record: ResponseRecord =
        serde_json::from_str(&encoded).map_err(|source| StreamFailure::Json { source })?;
    let frames = sse_chunks_from_response(&record).map_err(StreamFailure::Anthropic)?;
    Ok(frames.into_iter().map(Chunk::Bytes).collect())
}

// MockResponseIterator replays the sanitized response as one chat chunk, which Bedrock's guardrail already builds.
fn chat_chunks(body: &GuardrailValue) -> Result<Vec<Chunk>, StreamFailure> {
    match chat_chunk(body) {
        Some(StreamChunk::Json(value)) => Ok(vec![Chunk::Json(value)]),
        Some(StreamChunk::Bytes(bytes)) => Ok(vec![Chunk::Bytes(bytes)]),
        None => Err(StreamFailure::NotAChatResponse),
    }
}
