use betterlite_config::sections::settings::JsonValue;
use betterlite_context::non_default_params::filters::{Endpoint, non_default_kwargs};
use betterlite_core::api::responses_parameters::prompt_merge::{
    ClientMessage, input_to_chat_messages,
};
use betterlite_core::routes::CallType;
use betterlite_models::controls::json_value::JsonValue as ControlsValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::registry::prompt_registry_helpers::parse_prompt_version;

use super::apply::merge_failure;
use super::convert::{controls_of, decision_of, object_of, params_of, request_object, to_decision};
use super::{INPUT, MESSAGES, MODEL, PROMPT_ID, PROMPT_LABEL, PROMPT_VARIABLES, PROMPT_VERSION};
use crate::guardrails::callback_caps::errors::ProxyHookError;

pub(super) struct PreparedPrompt {
    pub(super) model: String,
    pub(super) messages: Vec<Json>,
    pub(super) original: Option<ControlsValue>,
    pub(super) client: Vec<ClientMessage>,
    pub(super) variables: Option<JsonObject>,
    pub(super) label: Option<String>,
    pub(super) version: Option<i64>,
    pub(super) non_default_params: JsonObject,
    pub(super) request_kwargs: JsonObject,
}

pub(super) fn prepare_request(
    data: &mut JsonMap,
    call_type: CallType,
) -> Result<PreparedPrompt, ProxyHookError> {
    let model = data
        .get(MODEL)
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned();
    let raw_version = data.remove(PROMPT_VERSION).as_ref().map(to_decision);
    let version = parse_prompt_version(raw_version.as_ref());
    let variables = take_variables(data)?;
    let label = take_label(data)?;
    let request_kwargs = request_object(data);
    let non_default_params = non_default_of(&request_kwargs);
    let (messages, original, client) = prompt_messages(data, call_type)?;
    Ok(PreparedPrompt {
        model,
        messages,
        original,
        client,
        variables,
        label,
        version,
        non_default_params,
        request_kwargs,
    })
}

// LiteLLM's get_non_default_completion_params over the request data
fn non_default_of(fields: &JsonObject) -> JsonObject {
    let params = params_of(fields);
    let filtered = non_default_kwargs(&params, Endpoint::Completion);
    object_of(&filtered)
}

fn prompt_messages(
    data: &JsonMap,
    call_type: CallType,
) -> Result<(Vec<Json>, Option<ControlsValue>, Vec<ClientMessage>), ProxyHookError> {
    if !matches!(call_type, CallType::Aresponses) {
        let messages = messages_field(data)?;
        return Ok((messages, None, Vec::new()));
    }
    let original = controls_of(
        &data
            .get(INPUT)
            .map_or(Json::Text(String::new()), to_decision),
    );
    let client = input_to_chat_messages(Some(&original)).map_err(merge_failure)?;
    let messages = client
        .iter()
        .map(|entry| decision_of(&entry.message))
        .collect();
    Ok((messages, Some(original), client))
}

fn messages_field(data: &JsonMap) -> Result<Vec<Json>, ProxyHookError> {
    match data.get(MESSAGES) {
        None | Some(JsonValue::Null) => Ok(Vec::new()),
        Some(JsonValue::Array(items)) => Ok(items.iter().map(to_decision).collect()),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Object(_),
        ) => Err(shape_error("messages must be a list")),
    }
}

pub(super) fn prompt_id_field(data: &JsonMap) -> Result<Option<String>, ProxyHookError> {
    match data.get(PROMPT_ID) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(text)) => Ok(Some(text.clone())),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(shape_error("prompt_id must be a string")),
    }
}

fn take_variables(data: &mut JsonMap) -> Result<Option<JsonObject>, ProxyHookError> {
    match data.remove(PROMPT_VARIABLES) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Object(fields)) => Ok(Some(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), to_decision(value)))
                .collect(),
        )),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Array(_),
        ) => Err(shape_error("prompt_variables must be an object")),
    }
}

fn take_label(data: &mut JsonMap) -> Result<Option<String>, ProxyHookError> {
    match data.remove(PROMPT_LABEL) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(text)) => Ok(Some(text)),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(shape_error("prompt_label must be a string")),
    }
}

fn shape_error(message: &str) -> ProxyHookError {
    ProxyHookError::Http {
        status: 400,
        detail: message.to_owned(),
    }
}
