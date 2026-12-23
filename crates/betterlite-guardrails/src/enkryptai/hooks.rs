use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks::{
    DuringCall, PostCall, PreCall,
};
use betterlite_streaming::stream_content_assembly::wire::Chunk;
use betterlite_streaming::stream_content_assembly::{ContentField, get_combined_content};

use super::EnkryptAiGuardrail;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_message_scope::StreamItem;
use crate::guardrail_selection::gate::GuardrailSelection as _;
use crate::tool_permission_requests::header_mutation::record_applied_guardrail;

type Data = BTreeMap<String, GuardrailValue>;

// LiteLLM's async_pre_call_hook: inspect each string message content, then record the guardrail
pub async fn async_pre_call_hook(
    guardrail: &EnkryptAiGuardrail,
    data: &mut Data,
) -> Result<(), GuardrailFailure> {
    if !guardrail
        .base
        .should_run_guardrail(&*data, PreCall, &BTreeSet::new())?
    {
        return Ok(());
    }
    let texts = message_texts(data);
    inspect_texts(guardrail, data, texts).await
}

// LiteLLM's async_moderation_hook: inspect the request alongside the model call
pub async fn async_moderation_hook(
    guardrail: &EnkryptAiGuardrail,
    data: &mut Data,
) -> Result<(), GuardrailFailure> {
    if !guardrail
        .base
        .should_run_guardrail(&*data, DuringCall, &BTreeSet::new())?
    {
        return Ok(());
    }
    let texts = message_texts(data);
    inspect_texts(guardrail, data, texts).await
}

// LiteLLM's async_post_call_success_hook: inspect string choice contents, skipping empty output
pub async fn async_post_call_success_hook(
    guardrail: &EnkryptAiGuardrail,
    data: &mut Data,
    response: &GuardrailValue,
) -> Result<(), GuardrailFailure> {
    if !guardrail
        .base
        .should_run_guardrail(&*data, PostCall, &BTreeSet::new())?
    {
        return Ok(());
    }
    if let GuardrailValue::Object(fields) = response
        && matches!(
            fields.get("object"),
            Some(GuardrailValue::Text(kind)) if kind == "chat.completion"
        )
    {
        let texts = choice_texts(response);
        if texts.is_empty() {
            tracing::warn!("EnkryptAI: not running guardrail. No output text in response");
            return Ok(());
        }
        return inspect_texts(guardrail, data, texts).await;
    }
    record_applied_guardrail(data, &guardrail.settings.guardrail_name);
    Ok(())
}

// LiteLLM passes the stream through; betterlite inspects the assembled output text before releasing it.
pub async fn async_streaming_iterator(
    guardrail: &EnkryptAiGuardrail,
    data: &mut Data,
    chunks: &[StreamItem],
) -> Result<(), GuardrailFailure> {
    if !guardrail
        .base
        .should_run_guardrail(&*data, PostCall, &BTreeSet::new())?
    {
        return Ok(());
    }
    let texts = stream_texts(chunks);
    if texts.is_empty() {
        tracing::warn!("EnkryptAI: not running guardrail. No output text in stream");
        return Ok(());
    }
    inspect_texts(guardrail, data, texts).await
}

async fn inspect_texts(
    guardrail: &EnkryptAiGuardrail,
    data: &mut Data,
    texts: Vec<String>,
) -> Result<(), GuardrailFailure> {
    for text in texts {
        guardrail.check_text(&text, data, None).await?;
    }
    record_applied_guardrail(data, &guardrail.settings.guardrail_name);
    Ok(())
}

fn message_texts(data: &Data) -> Vec<String> {
    let Some(GuardrailValue::Array(messages)) = data.get("messages") else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    for message in messages {
        if let GuardrailValue::Object(fields) = message
            && let Some(GuardrailValue::Text(content)) = fields.get("content")
        {
            texts.push(content.clone());
        }
    }
    texts
}

fn choice_texts(response: &GuardrailValue) -> Vec<String> {
    let GuardrailValue::Object(fields) = response else {
        return Vec::new();
    };
    let Some(GuardrailValue::Array(choices)) = fields.get("choices") else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    for choice in choices {
        if let GuardrailValue::Object(choice_fields) = choice
            && let Some(GuardrailValue::Object(message)) = choice_fields.get("message")
            && let Some(GuardrailValue::Text(content)) = message.get("content")
            && !content.is_empty()
        {
            texts.push(content.clone());
        }
    }
    texts
}

fn stream_texts(chunks: &[StreamItem]) -> Vec<String> {
    let parsed: Vec<Chunk> = chunks
        .iter()
        .filter_map(|item| match item {
            StreamItem::Json(value) => serde_json::to_value(value)
                .ok()
                .and_then(|encoded| serde_json::from_value::<Chunk>(encoded).ok()),
            StreamItem::Bytes(bytes) => serde_json::from_slice::<Chunk>(bytes).ok(),
        })
        .collect();
    match get_combined_content(&parsed, ContentField::Content) {
        Ok(text) if !text.is_empty() => vec![text],
        Ok(_) | Err(_) => Vec::new(),
    }
}
