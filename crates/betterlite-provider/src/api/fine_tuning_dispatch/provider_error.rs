use std::collections::BTreeMap;
use std::str::from_utf8;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::limits::body_text::{decode_value, header_encoding};
use betterlite_models::decisions::Json;
use betterlite_openai::aleph_alpha::adapter::mask_sensitive_info;
use betterlite_openai::request::is_credential_header;
use betterlite_redact::structured::REDACTED;
use http::header::{HeaderMap, HeaderValue};

use super::error::{FineTuningDispatchError, ResponseOrigin};

#[must_use]
pub fn provider_error(
    response: &UpstreamResponse,
    origin: ResponseOrigin,
) -> FineTuningDispatchError {
    let headers = response_headers(&response.headers);
    let content = match origin {
        ResponseOrigin::Sdk => response.body.clone(),
        ResponseOrigin::Vertex => masked_content(&response.body),
    };
    let body = serde_json::from_slice::<Json>(&content).unwrap_or_else(|_source| {
        Json::Text(from_utf8(&content).map(str::to_owned).unwrap_or_default())
    });
    FineTuningDispatchError::Provider {
        origin,
        status: response.status,
        body,
        content: content.into_boxed_slice(),
        headers,
    }
}

// Apply the HTTP handler's mask to each query value, keeping JSON delimiters and following fields.
pub(super) fn masked_content(bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    if !text.contains("key=") {
        return bytes.to_vec();
    }
    text.split('"')
        .map(|part| {
            part.split('&')
                .map(mask_sensitive_info)
                .collect::<Vec<_>>()
                .join("&")
        })
        .collect::<Vec<_>>()
        .join("\"")
        .into_bytes()
}

pub(super) fn response_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let encoding = header_encoding(headers);
    let mut kept = BTreeMap::new();
    for name in headers.keys() {
        let values = headers.get_all(name);
        let original = name
            .as_str()
            .strip_prefix("llm_provider-")
            .unwrap_or(name.as_str());
        let text = if is_credential_header(original) || values.iter().any(HeaderValue::is_sensitive)
        {
            REDACTED.to_owned()
        } else {
            values
                .iter()
                .map(|value| decode_value(value.as_bytes(), encoding))
                .collect::<Vec<_>>()
                .join(", ")
        };
        kept.insert(name.as_str().to_owned(), text);
    }
    kept
}

// a key-scan of the provider's error object, the shape the openai client reads
#[must_use]
pub fn error_message(body: &Json) -> String {
    let Json::Object(fields) = body else {
        return String::new();
    };
    let Some(Json::Object(error)) = fields.get("error") else {
        return String::new();
    };
    match error.get("message") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    }
}
