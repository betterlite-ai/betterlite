use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::input::PassThroughResponseBody;

// LiteLLM's `response_body if isinstance(response_body, dict) else {}`.
pub fn object_body(
    response_body: Option<&PassThroughResponseBody>,
) -> Result<JsonObject, serde_json::Error> {
    match response_body {
        Some(PassThroughResponseBody::Object(map)) => object_from_map(map),
        Some(PassThroughResponseBody::List(_)) | None => Ok(JsonObject::new()),
    }
}

// LiteLLM's TinyFish argument: the dict, or None for a missing or list body.
pub fn optional_object_body(
    response_body: Option<&PassThroughResponseBody>,
) -> Result<Option<JsonObject>, serde_json::Error> {
    match response_body {
        Some(PassThroughResponseBody::Object(map)) => Ok(Some(object_from_map(map)?)),
        Some(PassThroughResponseBody::List(_)) | None => Ok(None),
    }
}

// The request body as the typed JSON object the leaf handlers read.
pub fn object_from_map(map: &JsonMap) -> Result<JsonObject, serde_json::Error> {
    serde_json::from_value(serde_json::to_value(map)?)
}

// LiteLLM's Deepgram argument: only the object members of a list body, and empty for anything else.
pub fn list_members(
    response_body: Option<&PassThroughResponseBody>,
) -> Result<Vec<Json>, serde_json::Error> {
    let Some(PassThroughResponseBody::List(items)) = response_body else {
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

// httpx_response.content: the bytes a raw-body leaf decodes.
#[must_use]
pub fn body_bytes(body: &UpstreamBodyText) -> &[u8] {
    body_text(body).as_bytes()
}
