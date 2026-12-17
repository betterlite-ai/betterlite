use super::bedrock_convert::{chunk_item, failed, from_guardrail, record_view, to_guardrail};
use betterlite_bedrock::guardrail_hooks::{chunks::StreamChunk, errors::HookFailure};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::records::{
    ChoiceRecord, DeltaRecord, MessageRecord, ResponseRecord,
};
use betterlite_guardrails::anthropic_sse::assemble_anthropic_sse_stream::{
    SseAssembler, assemble_anthropic_sse_stream,
};
use betterlite_guardrails::anthropic_sse::error_frames::anthropic_sse_error_frames;
use betterlite_guardrails::anthropic_sse::is_raw_sse_stream;
use betterlite_guardrails::anthropic_sse::model_response_text;
use betterlite_guardrails::anthropic_sse::sse_chunks_from_response::sse_chunks_from_response;
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object as JsonObject;
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::Response as StreamedResponse;
struct AnthropicSseAssembler;
impl SseAssembler for AnthropicSseAssembler {
    async fn assemble(&self, sse_stream: &str, _model: &str) -> Option<ResponseRecord> {
        let events = parsed_sse_events(sse_stream);
        let mut id = String::new();
        let mut model = String::new();
        let mut content = String::new();
        let mut finish_reason = None;
        for event in &events {
            let Json::Object(fields) = event else {
                continue;
            };
            let Some(Json::Text(kind)) = fields.get("type") else {
                continue;
            };
            match kind.as_str() {
                "message_start" => {
                    if let Some(Json::Object(message)) = fields.get("message") {
                        if let Some(Json::Text(value)) = message.get("id") {
                            id = value.clone();
                        }
                        if let Some(Json::Text(value)) = message.get("model") {
                            model = value.clone();
                        }
                    }
                }
                "content_block_delta" => {
                    if let Some(Json::Object(delta)) = fields.get("delta")
                        && let Some(Json::Text(text)) = delta.get("text")
                    {
                        content.push_str(text);
                    }
                }
                "message_delta" => {
                    if let Some(Json::Object(delta)) = fields.get("delta")
                        && let Some(Json::Text(reason)) = delta.get("stop_reason")
                    {
                        finish_reason = Some(reason.clone());
                    }
                }
                _other => {}
            }
        }
        Some(ResponseRecord {
            id,
            model,
            choices: vec![ChoiceRecord {
                message: MessageRecord {
                    content: Some(content),
                    tool_calls: Vec::new(),
                    reasoning_content: String::new(),
                    thinking_blocks: None,
                    refusal: String::new(),
                    provider_specific_fields: JsonObject::new(),
                },
                delta: DeltaRecord::default(),
                finish_reason,
            }],
            usage: None,
        })
    }
}
pub(super) async fn assemble(
    chunks: &[StreamChunk],
    raw_sse: bool,
    now: i64,
) -> Option<GuardrailValue> {
    if raw_sse {
        let items: Vec<StreamItem> = chunks.iter().cloned().map(chunk_item).collect();
        let record = assemble_anthropic_sse_stream(&items, &AnthropicSseAssembler, true).await?;
        return Some(record_view(&record));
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
        StreamedResponse::Chat(chat) => to_guardrail(&*chat),
        StreamedResponse::Text(_) => None,
    }
}
pub(super) fn model_response_text_of(response: &GuardrailValue) -> String {
    from_guardrail::<ResponseRecord>(response)
        .map_or_else(String::new, |record| model_response_text(&record))
}
pub(super) fn reassemble_sse(response: &GuardrailValue) -> Result<Vec<Vec<u8>>, HookFailure> {
    let record: ResponseRecord = from_guardrail(response)
        .ok_or_else(|| failed("the assembled Anthropic stream is not a chat response"))?;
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
pub(super) fn is_raw_sse(chunks: &[StreamChunk]) -> bool {
    let items: Vec<StreamItem> = chunks.iter().cloned().map(chunk_item).collect();
    is_raw_sse_stream(&items)
}
