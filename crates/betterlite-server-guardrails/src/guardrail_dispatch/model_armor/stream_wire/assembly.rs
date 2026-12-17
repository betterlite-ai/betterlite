use std::convert::Infallible;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_anthropic::stream_events::StreamEventConverter;
use betterlite_anthropic::stream_state::state::{StreamOptions, StreamState, UuidV4};
use betterlite_anthropic::usage::ReasoningTokenCounter;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::responses_tool_namespaces::values::Fields;
use betterlite_core::guardrails::model_armor::streams::assembly::Assembly;
use betterlite_core::guardrails::model_armor::streams::chunk::Chunk;
use betterlite_core::guardrails::streaming_rewrite::shapes::StreamItem;
use betterlite_guardrails::anthropic_sse::sse_stream::{
    anthropic_message_start, joined_sse_stream, parsed_sse_events,
};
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

fn unix_seconds() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
}

pub(super) fn assemble_chat(chunks: &[Chunk]) -> Option<Assembly> {
    let mut records = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let Chunk::Json(GuardrailValue::Object(fields)) = chunk else {
            return None;
        };
        let encoded = serde_json::to_string(fields).ok()?;
        records.push(serde_json::from_str::<SteamChunk>(&encoded).ok()?);
    }
    let counter = CollectedCounter::bundled()?;
    let response = assemble_collected(&records, &counter, unix_seconds()).ok()??;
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
    now: i64,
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
    fields.insert("created".to_owned(), GuardrailValue::SignedInteger(now));
    let record_json = serde_json::to_string(&value).ok()?;
    serde_json::from_str::<SteamChunk>(&record_json).ok()
}

fn restore_anthropic_identity(body: &mut GuardrailValue, message_start: &Fields) {
    let GuardrailValue::Object(fields) = body else {
        return;
    };
    if let Some(Json::Text(message_id)) = message_start.get("id") {
        fields.insert("id".to_owned(), GuardrailValue::Text(message_id.clone()));
    }
    if let Some(Json::Text(model)) = message_start.get("model")
        && !model.is_empty()
    {
        fields.insert("model".to_owned(), GuardrailValue::Text(model.clone()));
    }
}

pub(super) fn assemble_anthropic(chunks: &[Chunk]) -> Option<Assembly> {
    let items: Vec<StreamItem> = chunks.iter().cloned().map(to_stream_item).collect();
    let joined = joined_sse_stream(&items)?;
    let events = parsed_sse_events(&joined);
    let message_start = anthropic_message_start(&events)?;
    let mut converter = StreamEventConverter {
        state: StreamState::new(StreamOptions::default(), &UuidV4),
        counter: ZeroReasoning,
        json_could_close: false,
    };
    let now = unix_seconds();
    let mut records = Vec::with_capacity(events.len());
    for event in &events {
        records.push(anthropic_record(event, &mut converter, now)?);
    }
    let counter = CollectedCounter::bundled()?;
    let response = assemble_collected(&records, &counter, now).ok()??;
    let Response::Chat(chat) = response else {
        return None;
    };
    let response_json = serde_json::to_string(&chat).ok()?;
    let mut body: GuardrailValue = serde_json::from_str(&response_json).ok()?;
    restore_anthropic_identity(&mut body, message_start);
    Some(Assembly::Model(body))
}
