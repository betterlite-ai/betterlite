use super::request::InteractionCreateRequest;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use serde::Serialize;
use serde_json::Number;
use std::collections::BTreeMap;
use std::time::Duration;
pub(crate) const ASYNC_FLAG: &str = "acreate_interaction";
pub(crate) const DEFAULT_PROVIDER: &str = "gemini";
#[derive(Default)]
pub(crate) struct EncodedRequest {
    pub(crate) input: Option<JsonValue>,
    pub(crate) tools: Option<JsonValue>,
    pub(crate) generation_config: Option<JsonValue>,
    pub(crate) environment: Option<JsonValue>,
    pub(crate) response_modalities: Option<JsonValue>,
    pub(crate) response_format: Option<JsonValue>,
}
pub(crate) fn encode_request(
    request: &InteractionCreateRequest<'_>,
) -> Result<EncodedRequest, serde_json::Error> {
    Ok(EncodedRequest {
        input: encoded_typed(request.input)?,
        tools: encoded_typed(request.tools)?,
        generation_config: match request.generation_config {
            Some(config) => Some(encode_json(config)?),
            None => None,
        },
        environment: match request.environment {
            Some(environment) => Some(encode_json(environment)?),
            None => None,
        },
        response_modalities: request.response_modalities.map(|items| {
            JsonValue::Array(
                items
                    .iter()
                    .map(|item| JsonValue::Text(item.clone()))
                    .collect(),
            )
        }),
        response_format: match request.response_format {
            Some(format) => Some(encode_json(format)?),
            None => None,
        },
    })
}
fn encoded_typed<T>(value: Option<&T>) -> Result<Option<JsonValue>, serde_json::Error>
where
    T: Serialize + ?Sized,
{
    let Some(value) = value else {
        return Ok(None);
    };
    let mut encoded = encode_json(value)?;
    prune_nulls(&mut encoded);
    Ok(Some(encoded))
}
fn encode_json<T>(value: &T) -> Result<JsonValue, serde_json::Error>
where
    T: Serialize + ?Sized,
{
    match serde_json::to_string(value) {
        Ok(encoded) => serde_json::from_str(&encoded),
        Err(source) => Err(source),
    }
}
fn prune_nulls(value: &mut JsonValue) {
    match value {
        JsonValue::Array(items) => {
            for item in items {
                prune_nulls(item);
            }
        }
        JsonValue::Object(fields) => {
            let kind = if let Some(JsonValue::Text(tag)) = fields.get("type") {
                tag.clone()
            } else {
                String::new()
            };
            fields.retain(|_, item| !matches!(item, JsonValue::Null));
            for (name, item) in fields.iter_mut() {
                let free_form = matches!(
                    (kind.as_str(), name.as_str()),
                    ("function", "parameters")
                        | ("function_call" | "mcp_server_tool_call", "arguments")
                        | ("function_result" | "mcp_server_tool_result", "result")
                );
                if !free_form {
                    prune_nulls(item);
                }
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) => {}
    }
}
pub(crate) fn params_value(params: &Params) -> JsonValue {
    JsonValue::Object(
        params
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
    )
}
fn extra_headers_value(headers: &BTreeMap<String, String>) -> JsonValue {
    JsonValue::Object(
        headers
            .iter()
            .map(|(name, value)| (name.clone(), JsonValue::Text(value.clone())))
            .collect(),
    )
}
fn timeout_value(timeout: Option<Duration>) -> JsonValue {
    timeout
        .and_then(|duration| Number::from_f64(duration.as_secs_f64()))
        .map_or(JsonValue::Null, JsonValue::Number)
}
fn optional_text(value: Option<&str>) -> JsonValue {
    match value {
        Some(text) => JsonValue::Text(String::from(text)),
        None => JsonValue::Null,
    }
}
fn request_params(request: &InteractionCreateRequest<'_>, encoded: &EncodedRequest) -> Params {
    let mut params = Params::new();
    params.insert(String::from("model"), optional_text(request.model));
    params.insert(String::from("agent"), optional_text(request.agent));
    params.extend(encoded_params(encoded));
    params.insert(
        String::from("system_instruction"),
        optional_text(request.system_instruction),
    );
    params.insert(
        String::from("stream"),
        request.stream.map_or(JsonValue::Null, JsonValue::Bool),
    );
    params.insert(
        String::from("store"),
        request.store.map_or(JsonValue::Null, JsonValue::Bool),
    );
    params.insert(
        String::from("background"),
        request.background.map_or(JsonValue::Null, JsonValue::Bool),
    );
    params.insert(
        String::from("response_mime_type"),
        optional_text(request.response_mime_type),
    );
    params.insert(
        String::from("previous_interaction_id"),
        optional_text(request.previous_interaction_id),
    );
    params
}
fn encoded_params(encoded: &EncodedRequest) -> Params {
    let input = encoded.input.clone().unwrap_or(JsonValue::Null);
    let tools = encoded.tools.clone().unwrap_or(JsonValue::Null);
    let generation_config = encoded.generation_config.clone().unwrap_or(JsonValue::Null);
    let environment = encoded.environment.clone().unwrap_or(JsonValue::Null);
    let response_modalities = encoded
        .response_modalities
        .clone()
        .unwrap_or(JsonValue::Null);
    let response_format = encoded.response_format.clone().unwrap_or(JsonValue::Null);
    Params::from([
        (String::from("input"), input),
        (String::from("tools"), tools),
        (String::from("generation_config"), generation_config),
        (String::from("environment"), environment),
        (String::from("response_modalities"), response_modalities),
        (String::from("response_format"), response_format),
    ])
}
fn transport_params(request: &InteractionCreateRequest<'_>) -> Params {
    let mut params = Params::new();
    params.insert(
        String::from("extra_headers"),
        extra_headers_value(&request.extra_headers),
    );
    params.insert(
        String::from("extra_body"),
        request.extra_body.map_or(JsonValue::Null, params_value),
    );
    params.insert(String::from("timeout"), timeout_value(request.timeout));
    params.insert(
        String::from("custom_llm_provider"),
        optional_text(request.custom_llm_provider),
    );
    params
}
pub(crate) fn completion_kwargs(
    request: &InteractionCreateRequest<'_>,
    encoded: &EncodedRequest,
    converted: &Params,
) -> Params {
    let mut params = request_params(request, encoded);
    params.extend(transport_params(request));
    params.insert(
        "kwargs".to_owned(),
        JsonValue::Object(
            converted
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        ),
    );
    params
}
pub(crate) fn overlay_kwargs(params: &mut Params, converted: &Params) {
    for (name, value) in converted {
        params.insert(name.clone(), value.clone());
    }
}
pub(crate) fn filter_extras(converted: &Params) -> Params {
    converted
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "api_base" | "api_key"))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}
pub(crate) fn litellm_metadata(extras: &Params) -> Params {
    match extras.get("litellm_metadata") {
        Some(JsonValue::Object(fields)) => fields
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Text(_)
            | JsonValue::Array(_),
        )
        | None => Params::new(),
    }
}
