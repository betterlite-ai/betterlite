use axum::extract::Request;
use axum::http::header;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_form::values::{FormFields, FormValue};

use super::body::{BodyReadError, read_form_body, request_json_body};
use crate::mcp::oauth_routes::wire::header_text;

// is_passthrough_request_streaming: only a JSON object, and only a literal true, carries the flag
#[must_use]
// ast-grep-ignore: no-one-line-functions - is_passthrough_request_streaming is exactly this one predicate
pub fn is_streaming_body(body: &JsonValue) -> bool {
    matches!(body.get("stream"), Some(JsonValue::Bool(true)))
}

// is_streaming_request_fn: a read decides POST requests, and no other method touches the body at all
pub async fn request_is_streaming(request: &mut Request) -> Result<bool, BodyReadError> {
    if request.method().as_str() != "POST" {
        return Ok(false);
    }
    if content_type(request).contains("multipart/form-data") {
        let fields = read_form_body(request).await?;
        let body = form_body_value(&fields);
        return Ok(is_streaming_body(&body));
    }
    let body = request_json_body(request).await?;
    Ok(is_streaming_body(&JsonValue::Object(
        body.into_iter().collect(),
    )))
}

// ast-grep-ignore: no-one-line-functions - Starlette's request.headers.get("content-type", ""), asked by three readers
pub(super) fn content_type(request: &Request) -> String {
    header_text(request.headers(), header::CONTENT_TYPE.as_str()).unwrap_or_default()
}

// is_json_content_type: the bare media type decides, so parameters and case do not
pub(super) fn is_json_content_type(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("application/json")
}

// get_form_data lifts the fields a form decoder yields into the JSON shape a truthiness check reads
pub(super) fn form_body_value(fields: &FormFields) -> JsonValue {
    JsonValue::Object(
        fields
            .iter()
            .map(|(name, value)| (name.clone(), form_value(value)))
            .collect(),
    )
}

fn form_value(value: &FormValue) -> JsonValue {
    match value {
        FormValue::Text(text) => JsonValue::String(text.clone()),
        FormValue::Upload(_) => JsonValue::Bool(true),
        FormValue::List(items) => JsonValue::Array(items.iter().map(form_value).collect()),
        FormValue::Number(number) => JsonValue::Number(number.clone()),
        FormValue::Other(json) => serde_json::to_value(json).unwrap_or_default(),
        FormValue::NonFinite(non_finite) => JsonValue::String(non_finite.token().to_owned()),
    }
}
