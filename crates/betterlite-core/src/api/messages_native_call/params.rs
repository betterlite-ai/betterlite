use betterlite_anthropic::anthropic_capability_catalog::{CatalogSources, DropParams};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Number;

use super::error::MessagesNativeCallError;
use super::prepare::Prepared;
use super::records::{DROP_PARAMS_KEY, MessagesNativeRequest};
use crate::api::messages_options::{ModelGate, requested_optional_params};

const CONTENT: &str = "content";
const PROVIDER_SPECIFIC_FIELDS: &str = "provider_specific_fields";

// get_requested_anthropic_messages_optional_param over LiteLLM's local_vars and the model gates
pub(super) fn native_params(
    prepared: &Prepared<'_>,
    catalogs: &CatalogSources<'_>,
) -> Result<IndexMap<String, Json>, MessagesNativeCallError> {
    let gate = ModelGate {
        model: prepared.resolved.model.as_str(),
        drop: DropParams {
            global: prepared.input.settings.behavior.drop_params,
            call: matches!(prepared.kwargs.get(DROP_PARAMS_KEY), Some(Json::Bool(true))),
        },
        custom_llm_provider: Some(prepared.resolved.provider.as_str()),
        catalogs,
    };
    let mut params = requested_optional_params(&local_vars(prepared)?, Some(&gate))?;
    auto_summarize(
        &mut params,
        prepared.input.settings.behavior.reasoning_auto_summary,
    );
    Ok(params)
}

// locals() at handler.py L478, overlaid with the caller's kwargs: every named argument plus the extras
fn local_vars(prepared: &Prepared<'_>) -> Result<IndexMap<String, Json>, MessagesNativeCallError> {
    let request = &prepared.input.request;
    let mut params = IndexMap::new();
    params.insert(
        "max_tokens".to_owned(),
        Json::Number(Number::from(prepared.max_tokens)),
    );
    if let Some(metadata) = &prepared.metadata {
        params.insert("metadata".to_owned(), metadata.to_json());
    }
    insert_present(&mut params, "stop_sequences", sequences(request));
    insert_present(&mut params, "system", prepared.system.clone());
    insert_number(&mut params, "temperature", request.temperature)?;
    insert_present(&mut params, "thinking", request.thinking.clone());
    insert_present(&mut params, "tool_choice", request.tool_choice.clone());
    insert_present(
        &mut params,
        "tools",
        request
            .tools
            .as_ref()
            .map(|tools| Json::List(tools.clone())),
    );
    insert_present(
        &mut params,
        "top_k",
        request.top_k.map(|value| Json::Number(Number::from(value))),
    );
    insert_number(&mut params, "top_p", request.top_p)?;
    insert_present(&mut params, "container", request.container.clone());
    params.insert("stream".to_owned(), Json::Bool(prepared.stream));
    for (key, value) in &prepared.kwargs {
        params.insert(key.clone(), value.clone());
    }
    Ok(params)
}

fn sequences(request: &MessagesNativeRequest) -> Option<Json> {
    request
        .stop_sequences
        .as_ref()
        .map(|sequences| Json::List(sequences.iter().cloned().map(Json::Text).collect()))
}

fn insert_present(params: &mut IndexMap<String, Json>, name: &'static str, value: Option<Json>) {
    if let Some(value) = value {
        params.insert(name.to_owned(), value);
    }
}

fn insert_number(
    params: &mut IndexMap<String, Json>,
    name: &'static str,
    value: Option<f64>,
) -> Result<(), MessagesNativeCallError> {
    let Some(raw) = value else {
        return Ok(());
    };
    let number =
        Number::from_f64(raw).ok_or(MessagesNativeCallError::Unrepresentable { field: name })?;
    params.insert(name.to_owned(), Json::Number(number));
    Ok(())
}

// is_reasoning_auto_summary_enabled: every thinking object not explicitly disabled asks for a summary
fn auto_summarize(params: &mut IndexMap<String, Json>, enabled: bool) {
    if !enabled {
        return;
    }
    let Some(Json::Object(fields)) = params.get("thinking") else {
        return;
    };
    if matches!(fields.get("type"), Some(Json::Text(kind)) if kind == "disabled") {
        return;
    }
    let mut rewritten = fields.clone();
    rewritten.insert("display".to_owned(), Json::Text("summarized".to_owned()));
    params.insert("thinking".to_owned(), Json::Object(rewritten));
}

// strip_provider_specific_fields_from_anthropic_messages: the native call never receives LiteLLM's own block keys
pub(super) fn strip_provider_specific_fields(messages: &[Json]) -> Vec<Json> {
    messages.iter().map(stripped_message).collect()
}

fn stripped_message(message: &Json) -> Json {
    let Json::Object(fields) = message else {
        return message.clone();
    };
    let Some(Json::List(content)) = fields.get(CONTENT) else {
        return message.clone();
    };
    let mut stripped = fields.clone();
    stripped.insert(
        CONTENT.to_owned(),
        Json::List(content.iter().map(stripped_block).collect()),
    );
    Json::Object(stripped)
}

fn stripped_block(block: &Json) -> Json {
    let Json::Object(fields) = block else {
        return block.clone();
    };
    if !fields.contains_key(PROVIDER_SPECIFIC_FIELDS) {
        return block.clone();
    }
    Json::Object(
        fields
            .iter()
            .filter(|(key, _value)| key.as_str() != PROVIDER_SPECIFIC_FIELDS)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}
