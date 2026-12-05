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
pub(crate) fn named_params(call: &DispatchCallParams) -> ParameterMap {
    let mut params = ParameterMap::new();
    params.insert(
        "include".to_owned(),
        call.include.as_ref().map_or(JsonValue::Null, json_value),
    );
    params.insert(
        "instructions".to_owned(),
        optional_text(call.instructions.as_deref()),
    );
    params.insert(
        "max_output_tokens".to_owned(),
        count_value(call.max_output_tokens),
    );
    params.insert(
        "prompt".to_owned(),
        call.prompt.as_ref().map_or(JsonValue::Null, json_value),
    );
    params.insert(
        "metadata".to_owned(),
        call.metadata.as_ref().map_or(JsonValue::Null, json_value),
    );
    params.insert(
        "parallel_tool_calls".to_owned(),
        call.parallel_tool_calls
            .map_or(JsonValue::Null, JsonValue::Bool),
    );
    params.insert(
        "reasoning".to_owned(),
        call.reasoning.as_ref().map_or(JsonValue::Null, json_value),
    );
    params.insert(
        "store".to_owned(),
        call.store.map_or(JsonValue::Null, JsonValue::Bool),
    );
    params.insert(
        "background".to_owned(),
        call.background.map_or(JsonValue::Null, JsonValue::Bool),
    );
    params.insert(
        "stream".to_owned(),
        call.stream.map_or(JsonValue::Null, JsonValue::Bool),
    );
    params.insert("temperature".to_owned(), float_value(call.temperature));
    params.insert(
        "text".to_owned(),
        call.text.as_ref().map_or(JsonValue::Null, json_value),
    );
    params.insert(
        "tool_choice".to_owned(),
        call.tool_choice
            .as_ref()
            .map_or(JsonValue::Null, json_value),
    );
    params.insert("top_p".to_owned(), float_value(call.top_p));
    params.insert(
        "truncation".to_owned(),
        optional_text(call.truncation.as_deref()),
    );
    params.insert("user".to_owned(), optional_text(call.user.as_deref()));
    params.insert(
        "extra_headers".to_owned(),
        call.extra_headers
            .as_ref()
            .map_or(JsonValue::Null, json_value),
    );
    params.insert(
        "extra_query".to_owned(),
        call.extra_query
            .as_ref()
            .map_or(JsonValue::Null, json_value),
    );
    params.insert(
        "extra_body".to_owned(),
        call.extra_body.as_ref().map_or(JsonValue::Null, json_value),
    );
    params.insert("timeout".to_owned(), float_value(call.timeout));
    params.insert(
        "custom_llm_provider".to_owned(),
        optional_text(call.custom_llm_provider.as_deref()),
    );
    params
}

fn optional_text(value: Option<&str>) -> JsonValue {
    match value {
        Some(text) => JsonValue::Text(text.to_owned()),
        None => JsonValue::Null,
    }
}

fn count_value(value: Option<i64>) -> JsonValue {
    match value {
        Some(count) => JsonValue::Number(Number::from(count)),
        None => JsonValue::Null,
    }
}

fn float_value(value: Option<f64>) -> JsonValue {
    match value.and_then(Number::from_f64) {
        Some(number) => JsonValue::Number(number),
        None => JsonValue::Null,
    }
}

fn id_or_null(value: Option<&str>) -> JsonValue {
    match value {
        Some(id) => JsonValue::Text(id.to_owned()),
        None => JsonValue::Null,
    }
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
    params.insert(
        "previous_response_id".to_owned(),
        id_or_null(input.request.previous_response_id.as_deref()),
    );
    let file_search = &input.file_search.call;
    params.insert(
        "service_tier".to_owned(),
        optional_text(file_search.service_tier.as_deref()),
    );
    params.insert(
        "safety_identifier".to_owned(),
        optional_text(file_search.safety_identifier.as_deref()),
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
