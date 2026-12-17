use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::guardrails::model_armor::streams::chunk::Chunk;
use betterlite_core::guardrails::model_armor::streams::surface::Surface;
use betterlite_guardrails::anthropic_sse::sse_chunks_from_response::sse_chunks_from_response;
use betterlite_guardrails::tool_permission::types::{mapping_value, object_list};

use super::StreamFailure;

pub(super) fn emit_sanitized(
    surface: Surface,
    body: &GuardrailValue,
) -> Result<Vec<Chunk>, StreamFailure> {
    match surface {
        Surface::AnthropicMessages => anthropic_chunks(body),
        Surface::ChatCompletions | Surface::Responses | Surface::OpaqueSse => Ok(chat_chunks(body)),
    }
}

fn anthropic_chunks(body: &GuardrailValue) -> Result<Vec<Chunk>, StreamFailure> {
    let encoded = serde_json::to_string(body).map_err(|source| StreamFailure::Json { source })?;
    let record: ResponseRecord =
        serde_json::from_str(&encoded).map_err(|source| StreamFailure::Json { source })?;
    let frames = sse_chunks_from_response(&record).map_err(StreamFailure::Anthropic)?;
    Ok(frames.into_iter().map(Chunk::Bytes).collect())
}

fn chat_chunks(body: &GuardrailValue) -> Vec<Chunk> {
    let GuardrailValue::Object(fields) = body else {
        return Vec::new();
    };
    let mut chunk = BTreeMap::new();
    for key in ["id", "created", "model"] {
        if let Some(value) = fields.get(key) {
            chunk.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(usage) = fields
        .get("usage")
        .filter(|value| !matches!(value, GuardrailValue::Null))
    {
        chunk.insert("usage".to_owned(), usage.clone());
    }
    chunk.insert(
        "object".to_owned(),
        GuardrailValue::Text("chat.completion.chunk".to_owned()),
    );
    let choices = fields
        .get("choices")
        .and_then(object_list)
        .map(|choices| choices.iter().map(choice_chunk).collect())
        .unwrap_or_default();
    chunk.insert("choices".to_owned(), GuardrailValue::Array(choices));
    vec![Chunk::Json(GuardrailValue::Object(chunk))]
}

fn choice_chunk(choice: &GuardrailValue) -> GuardrailValue {
    let mut fields = BTreeMap::new();
    fields.insert(
        "index".to_owned(),
        mapping_value(choice, "index")
            .cloned()
            .unwrap_or(GuardrailValue::Null),
    );
    fields.insert(
        "delta".to_owned(),
        mapping_value(choice, "message")
            .cloned()
            .unwrap_or(GuardrailValue::Null),
    );
    fields.insert(
        "finish_reason".to_owned(),
        mapping_value(choice, "finish_reason")
            .cloned()
            .unwrap_or(GuardrailValue::Null),
    );
    GuardrailValue::Object(fields)
}
