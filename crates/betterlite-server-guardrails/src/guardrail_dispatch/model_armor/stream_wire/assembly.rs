mod tests;

use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_anthropic::stream_events::StreamEventConverter;
use betterlite_anthropic::stream_state::state::{StreamOptions, StreamState, UuidV4};
use betterlite_anthropic::usage::ReasoningTokenCounter;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::guardrails::model_armor::streams::assembly::Assembly;
use betterlite_core::guardrails::model_armor::streams::chunk::Chunk;
use betterlite_core::guardrails::streaming_rewrite::shapes::StreamItem;
use betterlite_guardrails::anthropic_sse::assemble_anthropic_sse_stream::{
    SseAssembler, assemble_anthropic_sse_stream,
};
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_models::decisions::Json;
use betterlite_streaming::collected_assembly::assemble_collected;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::streamed_response_assembly::records::Chunk as SteamChunk;
use betterlite_streaming::streamed_response_assembly::response::Response;

use super::to_stream_item;

struct ZeroReasoning;

impl ReasoningTokenCounter for ZeroReasoning {
    type Failure = Infallible;

    fn count_reasoning_tokens(&self, _text: &str) -> Result<usize, Infallible> {
        Ok(0)
    }
}

fn unix_seconds(now: SystemTime) -> i64 {
    let elapsed = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
}

pub(super) fn assemble_chat(chunks: &[Chunk], now: SystemTime) -> Option<Assembly> {
    let mut records = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let Chunk::Json(GuardrailValue::Object(fields)) = chunk else {
            return None;
        };
        let encoded = serde_json::to_string(fields).ok()?;
        records.push(serde_json::from_str::<SteamChunk>(&encoded).ok()?);
    }
    let counter = CollectedCounter::bundled()?;
    let response = assemble_collected(&records, &counter, unix_seconds(now)).ok()??;
    let response_json = serde_json::to_string(&response).ok()?;
    let value: GuardrailValue = serde_json::from_str(&response_json).ok()?;
    match response {
        Response::Chat(_) => Some(Assembly::Model(value)),
        Response::Text(_) => Some(Assembly::Completion(value)),
    }
}

fn anthropic_record(
    event: &Json,
    converter: &mut StreamEventConverter<ZeroReasoning>,
    created: i64,
) -> Option<SteamChunk> {
    let parsed = converter.chunk_parser(event).ok()?;
    let chunk_json = serde_json::to_string(&parsed).ok()?;
    let mut value: GuardrailValue = serde_json::from_str(&chunk_json).ok()?;
    let GuardrailValue::Object(fields) = &mut value else {
        return None;
    };
    fields.insert(
        "object".to_owned(),
        GuardrailValue::Text("chat.completion.chunk".to_owned()),
    );
    fields.insert("created".to_owned(), GuardrailValue::SignedInteger(created));
    let record_json = serde_json::to_string(&value).ok()?;
    serde_json::from_str::<SteamChunk>(&record_json).ok()
}

// The passthrough handler's event decoder over the parsed frames, then the collected builder over its chunks.
// ResponseRecord only deserializes, so the assembled chat body is kept beside the record the shared helper restores.
struct AnthropicAssembler {
    created: i64,
    body: OnceLock<GuardrailValue>,
}

impl AnthropicAssembler {
    fn record(&self, sse_stream: &str) -> Option<ResponseRecord> {
        let events = parsed_sse_events(sse_stream);
        let mut converter = StreamEventConverter {
            state: StreamState::new(StreamOptions::default(), &UuidV4),
            counter: ZeroReasoning,
            json_could_close: false,
        };
        let mut records = Vec::with_capacity(events.len());
        for event in &events {
            records.push(anthropic_record(event, &mut converter, self.created)?);
        }
        let counter = CollectedCounter::bundled()?;
        let Response::Chat(chat) = assemble_collected(&records, &counter, self.created).ok()??
        else {
            return None;
        };
        let chat_json = serde_json::to_string(&chat).ok()?;
        let record = serde_json::from_str(&chat_json).ok()?;
        drop(self.body.set(serde_json::from_str(&chat_json).ok()?));
        Some(record)
    }
}

impl SseAssembler for AnthropicAssembler {
    fn assemble(
        &self,
        sse_stream: &str,
        _model: &str,
    ) -> impl Future<Output = Option<ResponseRecord>> + Send {
        ready(self.record(sse_stream))
    }
}

pub(super) async fn assemble_anthropic(chunks: &[Chunk], now: SystemTime) -> Option<Assembly> {
    let items: Vec<StreamItem> = chunks.iter().cloned().map(to_stream_item).collect();
    let assembler = AnthropicAssembler {
        created: unix_seconds(now),
        body: OnceLock::new(),
    };
    let record = assemble_anthropic_sse_stream(&items, &assembler, true).await?;
    let mut body = assembler.body.into_inner()?;
    if let GuardrailValue::Object(fields) = &mut body {
        fields.insert("id".to_owned(), GuardrailValue::Text(record.id));
        fields.insert("model".to_owned(), GuardrailValue::Text(record.model));
    }
    Some(Assembly::Model(body))
}
