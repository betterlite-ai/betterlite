use super::bedrock_convert::{chunk_item, convert, failed, record_view};
use betterlite_bedrock::guardrail_hooks::{chunks::StreamChunk, errors::HookFailure};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::records::{
    ChoiceRecord, DeltaRecord, MessageRecord, ResponseRecord,
};
use betterlite_guardrails::anthropic_sse::assemble_anthropic_sse_stream::{
    SseAssembler, assemble_anthropic_sse_stream,
};
use betterlite_guardrails::anthropic_sse::error_frames::anthropic_sse_error_frames;
use betterlite_guardrails::anthropic_sse::model_response_text::model_response_text;
use betterlite_guardrails::anthropic_sse::sse_chunks_from_response::sse_chunks_from_response;
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object as JsonObject;
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::Response as StreamedResponse;
struct AnthropicSseAssembler;
#[derive(Default)]
struct Accumulated {
    id: String,
    model: String,
    content: String,
    finish_reason: Option<String>,
}
impl Accumulated {
    fn apply(&mut self, event: &Json) {
        let Some(kind) = event_kind(event) else {
            return;
        };
        match kind {
            "message_start" => self.start(event),
            "content_block_delta" => self.append(event),
            "message_delta" => self.finish(event),
            _other => {}
        }
    }
    fn start(&mut self, event: &Json) {
        if let Some(value) = text_at(event, "message", "id") {
            value.clone_into(&mut self.id);
        }
        if let Some(value) = text_at(event, "message", "model") {
            value.clone_into(&mut self.model);
        }
    }
    fn append(&mut self, event: &Json) {
        if let Some(text) = text_at(event, "delta", "text") {
            self.content.push_str(text);
        }
    }
    fn finish(&mut self, event: &Json) {
        if let Some(reason) = text_at(event, "delta", "stop_reason") {
            self.finish_reason = Some(reason.to_owned());
        }
    }
}
fn event_kind(event: &Json) -> Option<&str> {
    let Json::Object(fields) = event else {
        return None;
    };
    let Some(Json::Text(kind)) = fields.get("type") else {
        return None;
    };
    Some(kind.as_str())
}
fn text_at<'event>(event: &'event Json, outer: &str, inner: &str) -> Option<&'event str> {
    let Json::Object(fields) = event else {
        return None;
    };
    let Some(Json::Object(nested)) = fields.get(outer) else {
        return None;
    };
    let Some(Json::Text(text)) = nested.get(inner) else {
        return None;
    };
    Some(text.as_str())
}
impl SseAssembler for AnthropicSseAssembler {
    async fn assemble(&self, sse_stream: &str, _model: &str) -> Option<ResponseRecord> {
        let mut state = Accumulated::default();
        for event in &parsed_sse_events(sse_stream) {
            state.apply(event);
        }
        Some(ResponseRecord {
            id: state.id,
            model: state.model,
            choices: vec![ChoiceRecord {
                message: MessageRecord {
                    content: Some(state.content),
                    tool_calls: Vec::new(),
                    reasoning_content: String::new(),
                    thinking_blocks: None,
                    refusal: String::new(),
                    provider_specific_fields: JsonObject::new(),
                },
                delta: DeltaRecord::default(),
                finish_reason: state.finish_reason,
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
        StreamedResponse::Chat(chat) => convert(&*chat),
        StreamedResponse::Text(_) => None,
    }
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
