use betterlite_models::controls::json_value::JsonValue;
use serde_json::Number;

use crate::api::responses_json::{decision_json, json_value};
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_tool_namespaces::values::Fields;

use super::records::{DispatchCallParams, ResponsesMcpDispatchInput};

// the two kwargs the file search arm drops before its provider calls (main.py:1086-L1087)
const LITELLM_CALL_ID: &str = "litellm_call_id";
const ASYNC_ENTRY: &str = "aresponses";

// the named parameters aresponses_api_with_mcp builds its call_params from (main.py:215-L237)
#[expect(
    clippy::too_many_lines,
    reason = "one row per key of LiteLLM's call_params dict"
)]
pub(crate) fn named_params(call: &DispatchCallParams) -> ParameterMap {
    [
        (
            "include",
            call.include.as_ref().map_or(JsonValue::Null, json_value),
        ),
        (
            "instructions",
            call.instructions
                .as_deref()
                .map_or_else(|| JsonValue::Null, |text| JsonValue::Text(text.to_owned())),
        ),
        (
            "max_output_tokens",
            call.max_output_tokens.map_or_else(
                || JsonValue::Null,
                |count| JsonValue::Number(Number::from(count)),
            ),
        ),
        (
            "prompt",
            call.prompt.as_ref().map_or(JsonValue::Null, json_value),
        ),
        (
            "metadata",
            call.metadata.as_ref().map_or(JsonValue::Null, json_value),
        ),
        (
            "parallel_tool_calls",
            call.parallel_tool_calls
                .map_or(JsonValue::Null, |flag| JsonValue::Bool(flag.0)),
        ),
        (
            "reasoning",
            call.reasoning.as_ref().map_or(JsonValue::Null, json_value),
        ),
        (
            "store",
            call.store
                .map_or(JsonValue::Null, |flag| JsonValue::Bool(flag.0)),
        ),
        (
            "background",
            call.background
                .map_or(JsonValue::Null, |flag| JsonValue::Bool(flag.0)),
        ),
        (
            "stream",
            call.stream
                .map_or(JsonValue::Null, |flag| JsonValue::Bool(flag.0)),
        ),
        (
            "temperature",
            call.temperature
                .and_then(Number::from_f64)
                .map_or_else(|| JsonValue::Null, JsonValue::Number),
        ),
        (
            "text",
            call.text.as_ref().map_or(JsonValue::Null, json_value),
        ),
        (
            "tool_choice",
            call.tool_choice
                .as_ref()
                .map_or(JsonValue::Null, json_value),
        ),
        (
            "top_p",
            call.top_p
                .and_then(Number::from_f64)
                .map_or_else(|| JsonValue::Null, JsonValue::Number),
        ),
        (
            "truncation",
            call.truncation
                .as_deref()
                .map_or_else(|| JsonValue::Null, |text| JsonValue::Text(text.to_owned())),
        ),
        (
            "user",
            call.user
                .as_deref()
                .map_or_else(|| JsonValue::Null, |text| JsonValue::Text(text.to_owned())),
        ),
        (
            "extra_headers",
            call.extra_headers
                .as_ref()
                .map_or(JsonValue::Null, json_value),
        ),
        (
            "extra_query",
            call.extra_query
                .as_ref()
                .map_or(JsonValue::Null, json_value),
        ),
        (
            "extra_body",
            call.extra_body.as_ref().map_or(JsonValue::Null, json_value),
        ),
        (
            "timeout",
            call.timeout
                .and_then(Number::from_f64)
                .map_or_else(|| JsonValue::Null, JsonValue::Number),
        ),
        (
            "custom_llm_provider",
            call.custom_llm_provider
                .as_deref()
                .map_or_else(|| JsonValue::Null, |text| JsonValue::Text(text.to_owned())),
        ),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

fn insert_text(params: &mut ParameterMap, name: &str, value: Option<&str>) {
    let text = value.map_or_else(|| JsonValue::Null, |text| JsonValue::Text(text.to_owned()));
    params.insert(name.to_owned(), text);
}

fn names_value(names: Option<&[String]>) -> JsonValue {
    names.map_or(JsonValue::Null, |found| {
        JsonValue::Array(found.iter().cloned().map(JsonValue::Text).collect())
    })
}

// call_params: the named parameters, then every caller kwarg, then the re-entry guard (main.py:215-L237)
pub(crate) fn mcp_call_params(input: &ResponsesMcpDispatchInput) -> ParameterMap {
    let mut params = named_params(&input.call);
    for (name, value) in &input.kwargs {
        params.insert(name.clone(), value.clone());
    }
    params.insert("_skip_mcp_handler".to_owned(), JsonValue::Bool(true));
    params
}

// emulated_kwargs: the named parameters, the four file search extras and the caller's kwargs (main.py:1094-L1113)
pub(crate) fn emulated_kwargs(input: &ResponsesMcpDispatchInput) -> Fields {
    let mut params = named_params(&input.call);
    let file_search = &input.file_search.call;
    insert_text(
        &mut params,
        "previous_response_id",
        input.request.previous_response_id.as_deref(),
    );
    insert_text(
        &mut params,
        "service_tier",
        file_search.service_tier.as_deref(),
    );
    insert_text(
        &mut params,
        "safety_identifier",
        file_search.safety_identifier.as_deref(),
    );
    params.insert(
        "text_format".to_owned(),
        file_search
            .text_format
            .as_ref()
            .map_or(JsonValue::Null, json_value),
    );
    params.insert(
        "allowed_openai_params".to_owned(),
        names_value(file_search.allowed_openai_params.as_deref()),
    );
    if input.file_search.use_chat_completions_api {
        params.insert("use_chat_completions_api".to_owned(), JsonValue::Bool(true));
    }
    for (name, value) in &input.kwargs {
        if name != LITELLM_CALL_ID && name != ASYNC_ENTRY {
            params.insert(name.clone(), value.clone());
        }
    }
    params
        .into_iter()
        .map(|(name, value)| (name, decision_json(&value)))
        .collect()
}
