use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::input::PassThroughResponseBody;

// LiteLLM's response body argument: present only when the reply carried a parsed body.
pub type Body<'body> = Option<&'body PassThroughResponseBody>;

// LiteLLM's `response_body if isinstance(response_body, dict) else {}`.
pub fn object_body(body: Body<'_>) -> Result<JsonObject, serde_json::Error> {
    match body {
        Some(PassThroughResponseBody::Object(map)) => object_from_map(map),
        Some(PassThroughResponseBody::List(_)) | None => Ok(JsonObject::new()),
    }
}

// LiteLLM's TinyFish argument: the dict, or None for a missing or list body.
pub fn optional_object_body(body: Body<'_>) -> Result<Option<JsonObject>, serde_json::Error> {
    match body {
        Some(PassThroughResponseBody::Object(map)) => Ok(Some(object_from_map(map)?)),
        Some(PassThroughResponseBody::List(_)) | None => Ok(None),
    }
}

// The request body as the typed JSON object the leaf handlers read.
pub fn object_from_map(map: &JsonMap) -> Result<JsonObject, serde_json::Error> {
    let mut object = JsonObject::with_capacity(map.len());
    for (key, value) in map {
        object.insert(key.clone(), serde_json::from_value(value.clone())?);
    }
    Ok(object)
}

// LiteLLM's Deepgram argument: only the object members of a list body, and empty for anything else.
pub fn list_members(body: Body<'_>) -> Result<Vec<Json>, serde_json::Error> {
    let Some(PassThroughResponseBody::List(items)) = body else {
        return Ok(Vec::new());
    };
    let mut members = Vec::with_capacity(items.len());
    for item in items {
        members.push(Json::Object(object_from_map(item)?));
    }
    Ok(members)
}

// httpx_response.text; a body the proxy never read is empty text.
#[must_use]
pub fn body_text(body: &UpstreamBodyText) -> &str {
    match body {
        UpstreamBodyText::Read(text) => text,
        UpstreamBodyText::NotRead => "",
    }
}
