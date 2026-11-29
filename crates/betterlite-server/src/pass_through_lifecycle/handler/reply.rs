use betterlite_core::api::request_destination::RequestData;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;

use crate::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;

// httpx decodes header bytes as latin-1 and joins a repeated header's values with ", "
pub(super) fn index_map_of(headers: &HeaderMap) -> IndexMap<String, String> {
    let mut entries = IndexMap::new();
    for (name, value) in headers {
        let text: String = value.as_bytes().iter().copied().map(char::from).collect();
        if let Some(existing) = entries.get_mut(name.as_str()) {
            existing.push_str(", ");
            existing.push_str(&text);
        } else {
            entries.insert(name.as_str().to_owned(), text);
        }
    }
    entries
}

// the streaming branches have no custom headers, so the hook updates the response's own map
pub(super) fn apply_header_map(
    mut headers: HeaderMap,
    extra: Option<IndexMap<String, String>>,
) -> HeaderMap {
    let Some(entries) = extra else {
        return headers;
    };
    for (name, value) in entries {
        let Ok(parsed_name) = HeaderName::from_bytes(name.as_bytes()) else {
            tracing::warn!(header = %name, "a hook response header name cannot be sent");
            continue;
        };
        let Ok(parsed_value) = HeaderValue::try_from(value.as_str()) else {
            tracing::warn!(header = %name, "a hook response header value cannot be sent");
            continue;
        };
        headers.insert(parsed_name, parsed_value);
    }
    headers
}

pub(super) fn request_data_of(body: &JsonMap) -> Result<RequestData, serde_json::Error> {
    let encoded = serde_json::to_value(body)?;
    serde_json::from_value(encoded)
}

pub(super) fn json_map_of(data: &RequestData) -> Result<JsonMap, serde_json::Error> {
    let encoded = serde_json::to_value(data)?;
    serde_json::from_value(encoded)
}

pub(super) fn body_json(body: &JsonMap) -> Option<Json> {
    let encoded = serde_json::to_value(body).ok()?;
    serde_json::from_value(encoded).ok()
}

// get_response_body: a body that is not JSON, or is JSON null, is no body at all
pub(super) fn parse_body(bytes: &[u8]) -> Option<Json> {
    match serde_json::from_slice::<Json>(bytes) {
        Ok(Json::Null) | Err(_) => None,
        Ok(parsed) => Some(parsed),
    }
}

// the success handler's body type holds an object or a list of objects, and nothing else
pub(super) fn response_body_of(parsed: Option<&Json>) -> Option<PassThroughResponseBody> {
    match parsed? {
        Json::Object(fields) => json_map_of(fields)
            .ok()
            .map(PassThroughResponseBody::Object),
        Json::List(items) => {
            let mut maps = Vec::new();
            for item in items {
                let Json::Object(fields) = item else {
                    return None;
                };
                maps.push(json_map_of(fields).ok()?);
            }
            Some(PassThroughResponseBody::List(maps))
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => None,
    }
}

// with_call_id: the same object, with the call id added or replaced in place
pub(super) fn with_call_id(object: &IndexMap<String, Json>, call_id: &str) -> Json {
    let mut fields = object.clone();
    fields.insert("litellm_call_id".to_owned(), Json::Text(call_id.to_owned()));
    Json::Object(fields)
}

pub(super) fn json_bytes(value: &Json) -> Result<Bytes, PrivateJsonError> {
    let text = safe_dumps(value, DEFAULT_MAX_RECURSE_DEPTH, None)?;
    Ok(Bytes::from(text.into_bytes()))
}

// type(response_body).__name__ as the debug line spells it
pub(super) fn json_type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "NoneType",
        Json::Bool(_) => "bool",
        Json::Number(number) if number.is_i64() || number.is_u64() => "int",
        Json::Number(_) => "float",
        Json::Text(_) => "str",
        Json::List(_) => "list",
        Json::Object(_) => "dict",
    }
}

// the hook data: the request body with its metadata carrying the guardrails that must run
pub(super) fn guardrail_hook_data(
    body: &JsonMap,
    guardrails: &[String],
) -> Result<RequestData, serde_json::Error> {
    let mut data = request_data_of(body)?;
    let mut metadata = match data.get("metadata") {
        Some(Json::Object(fields)) => fields.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => IndexMap::new(),
    };
    metadata.insert(
        "guardrails".to_owned(),
        Json::List(guardrails.iter().cloned().map(Json::Text).collect()),
    );
    data.insert("metadata".to_owned(), Json::Object(metadata));
    Ok(data)
}
