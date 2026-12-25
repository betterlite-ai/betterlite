use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::rest_access::headers::McpRequestHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::mcp::hook_payloads::ToolArguments;

use super::failure::ToolCallFailure;

pub(super) fn body_text<'body>(
    body: &'body JsonMap,
    field: &str,
) -> Result<Option<&'body str>, ToolCallFailure> {
    match body.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(text)) => Ok(Some(text.as_str())),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(ToolCallFailure::field_type(field, "a string")),
    }
}

// A field the endpoint requires: absent, null and an empty string are the same 400 missing_parameter
pub(super) fn required_text(body: &JsonMap, field: &str) -> Result<String, ToolCallFailure> {
    match body_text(body, field)? {
        Some(text) if !text.is_empty() => Ok(text.to_owned()),
        Some(_) | None => Err(ToolCallFailure::missing_parameter(field)),
    }
}

pub(super) fn body_arguments(body: &JsonMap) -> Result<ToolArguments, ToolCallFailure> {
    match body.get("arguments") {
        None | Some(JsonValue::Null) => Ok(ToolArguments::new()),
        Some(JsonValue::Object(fields)) => {
            Ok(serde_json::from_value(JsonValue::Object(fields.clone()))?)
        }
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Array(_),
        ) => Err(ToolCallFailure::field_type("arguments", "a JSON object")),
    }
}

// LiteLLM merges model_group into the body's metadata; a non-object metadata value is a 400 that names the field
pub(super) fn merge_model_group(
    body: &mut JsonMap,
    tool_name: &str,
) -> Result<(), ToolCallFailure> {
    let mut metadata = match body.get("metadata") {
        None | Some(JsonValue::Null) => JsonMap::new(),
        Some(JsonValue::Object(fields)) => fields.clone(),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Array(_),
        ) => return Err(ToolCallFailure::field_type("metadata", "a JSON object")),
    };
    metadata.insert(
        "model_group".to_owned(),
        JsonValue::String(format!("MCP: {tool_name}")),
    );
    body.insert("metadata".to_owned(), JsonValue::Object(metadata));
    Ok(())
}

pub(super) fn optional_text<'arguments>(
    arguments: &'arguments ToolArguments,
    field: &str,
) -> Result<Option<&'arguments str>, ToolCallFailure> {
    let Some(value) = arguments.get(field) else {
        return Ok(None);
    };
    match value {
        Json::Null => Ok(None),
        Json::Text(text) => Ok(Some(text.as_str())),
        Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            Err(ToolCallFailure::field_type(field, "a string"))
        }
    }
}

pub(super) fn nested_arguments(
    arguments: &ToolArguments,
) -> Result<ToolArguments, ToolCallFailure> {
    let Some(value) = arguments.get("arguments") else {
        return Ok(ToolArguments::new());
    };
    match value {
        Json::Null => Ok(ToolArguments::new()),
        Json::Object(fields) => Ok(fields.clone()),
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            Err(ToolCallFailure::field_type("arguments", "a JSON object"))
        }
    }
}

// LiteLLM puts the parsed MCP credential headers on the data dict before the stamp and the access check
pub(super) fn insert_auth_headers(data: &mut JsonMap, mcp: &McpRequestHeaders) {
    if let Some(header) = &mcp.mcp_auth_header
        && !header.expose_secret().is_empty()
    {
        data.insert(
            "mcp_auth_header".to_owned(),
            JsonValue::String(header.expose_secret().to_owned()),
        );
    }
    if !mcp.server_auth_headers.is_empty() {
        let servers: JsonMap = mcp
            .server_auth_headers
            .iter()
            .map(|(server, values)| (server.clone(), JsonValue::Object(secret_map(values.iter()))))
            .collect();
        data.insert(
            "mcp_server_auth_headers".to_owned(),
            JsonValue::Object(servers),
        );
    }
    data.insert(
        "raw_headers".to_owned(),
        JsonValue::Object(secret_map(mcp.raw_headers.iter())),
    );
}

fn secret_map<'pair, I>(pairs: I) -> JsonMap
where
    I: Iterator<Item = (&'pair String, &'pair SecretString)>,
{
    pairs
        .map(|(name, value)| {
            (
                name.clone(),
                JsonValue::String(value.expose_secret().to_owned()),
            )
        })
        .collect()
}
