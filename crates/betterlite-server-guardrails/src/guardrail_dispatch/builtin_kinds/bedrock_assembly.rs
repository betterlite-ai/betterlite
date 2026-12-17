use super::bedrock_convert::{chunk_item, convert, failed};
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_bedrock::guardrail_hooks::{chunks::StreamChunk, errors::HookFailure};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_guardrails::anthropic_sse::error_frames::anthropic_sse_error_frames;
use betterlite_guardrails::anthropic_sse::model_response_text::model_response_text;
use betterlite_guardrails::anthropic_sse::sse_chunks_from_response::sse_chunks_from_response;
use betterlite_guardrails::anthropic_sse::sse_stream::{
    anthropic_message_start, joined_sse_stream, parsed_sse_events,
};
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::tool_permission_responses::stream_assembly::assemble_anthropic_chat;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::collected_assembly::{
    assemble_collected, counter::CollectedCounter, silent::NoCosts,
};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::Response as StreamedResponse;
use std::sync::Arc;
pub(super) async fn assemble(
    chunks: &[StreamChunk],
    raw_sse: bool,
    now: i64,
) -> Option<GuardrailValue> {
    if raw_sse {
        return assemble_anthropic(chunks, now).await;
    }
    let records = chunks
        .iter()
        .map(|chunk| match chunk {
            StreamChunk::Json(value) => serde_json::to_value(value)
                .ok()
                .and_then(|encoded| serde_json::from_value::<Chunk>(encoded).ok()),
            StreamChunk::Bytes(_) => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let counter = CollectedCounter::bundled()?;
    match assemble_collected(&records, &counter, now).ok()?? {
        StreamedResponse::Chat(chat) => convert(&*chat),
        StreamedResponse::Text(_) => None,
    }
}
async fn assemble_anthropic(chunks: &[StreamChunk], now: i64) -> Option<GuardrailValue> {
    let items: Vec<StreamItem> = chunks.iter().cloned().map(chunk_item).collect();
    let events = parsed_sse_events(&joined_sse_stream(&items)?);
    let start = anthropic_message_start(&events)?;
    let counter = CollectedCounter::bundled()?;
    let services = StreamServices {
        costs: &NoCosts,
        counter: &counter,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).ok()?),
        ids: &UuidV4,
        now,
    };
    let mut chat = assemble_anthropic_chat(&events, &services).await?;
    if let Some(Json::Text(id)) = start.get("id") {
        chat.id.clone_from(id);
    }
    if let Some(Json::Text(model)) = start.get("model") {
        chat.model.clone_from(model);
    }
    convert(&chat)
}
pub(super) fn model_response_text_of(response: &GuardrailValue) -> String {
    match convert::<ResponseRecord, _>(response) {
        Some(record) => model_response_text(&record),
        None => String::new(),
    }
}
pub(super) fn reassemble_sse(response: &GuardrailValue) -> Result<Vec<Vec<u8>>, HookFailure> {
    let Some(record) = convert::<ResponseRecord, _>(response) else {
        return Err(failed(
            "the assembled Anthropic stream is not a chat response",
        ));
    };
    sse_chunks_from_response(&record).map_err(|error| failed(&error.to_string()))
}
pub(super) fn error_frames(message: &str) -> Vec<StreamChunk> {
    match anthropic_sse_error_frames(message) {
        Ok(frames) => frames.into_iter().map(StreamChunk::Bytes).collect(),
        Err(error) => {
            tracing::warn!("the Anthropic guardrail error frame could not be written: {error}");
            Vec::new()
        }
    }
}
