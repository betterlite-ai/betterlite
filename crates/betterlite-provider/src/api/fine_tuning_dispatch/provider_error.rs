use std::collections::BTreeMap;
use std::str::from_utf8;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::limits::body_text::{decode_value, header_encoding};
use betterlite_http::proxy::outbound::{OutboundRequest, merge_query};
use betterlite_models::decisions::Json;
use betterlite_openai::aleph_alpha::adapter::mask_sensitive_info;
use betterlite_openai::request::is_credential_header;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use http::header::{HeaderMap, HeaderValue};
use url::{Position, form_urlencoded};

use super::error::{FineTuningDispatchError, ResponseOrigin, WireResponse};

impl From<&OutboundRequest> for WireResponse {
    fn from(request: &OutboundRequest) -> Self {
        let mut url = request.url.clone();
        merge_query(&mut url, &request.query);
        let target = &url[Position::BeforeHost..Position::AfterPath];
        let mut sanitized = format!("{}://{}", url.scheme(), mask_keys(target));
        if let Some(query) = url.query() {
            sanitized.push('?');
            sanitized.push_str(&masked_query(query));
        }
        Self {
            url: sanitized,
            method: request.method.clone(),
            bytes: Vec::new(),
        }
    }
}

// Decode names for the credential check while keeping the original encoding of ordinary parameters.
fn masked_query(query: &str) -> String {
    let masker = SensitiveDataMasker::default();
    query
        .split('&')
        .map(|pair| {
            if let Some((name, _)) = pair.split_once('=')
                && !name.ends_with("key")
                && let Some((decoded, _)) = form_urlencoded::parse(pair.as_bytes()).next()
                && masker.is_sensitive_key(&decoded, &[])
            {
                return format!("{name}={REDACTED}");
            }
            mask_sensitive_info(pair)
        })
        .collect::<Vec<_>>()
        .join("&")
}

#[must_use]
pub fn provider_error(
    response: &UpstreamResponse,
    origin: ResponseOrigin,
    mut wire: WireResponse,
) -> FineTuningDispatchError {
    let mut headers = response_headers(&response.headers);
    wire.bytes = match origin {
        ResponseOrigin::Sdk => response.body.clone(),
        ResponseOrigin::Vertex => {
            headers.remove("content-encoding");
            headers.remove("content-length");
            masked_content(&response.body)
        }
    };
    let body = serde_json::from_slice::<Json>(&wire.bytes).unwrap_or_else(|_source| {
        Json::Text(
            from_utf8(&wire.bytes)
                .map(str::to_owned)
                .unwrap_or_default(),
        )
    });
    FineTuningDispatchError::Provider {
        origin,
        status: response.status,
        body,
        wire: Box::new(wire),
        headers,
    }
}

fn mask_keys(text: &str) -> String {
    text.split('&')
        .map(mask_sensitive_info)
        .collect::<Vec<_>>()
        .join("&")
}

fn mask_strings(body: &mut Json, changed: &mut bool) {
    match body {
        Json::Text(text) => {
            if text.contains("key=") {
                *text = mask_keys(text);
                *changed = true;
            }
        }
        Json::Object(fields) => {
            for field in fields.values_mut() {
                mask_strings(field, changed);
            }
        }
        Json::List(items) => {
            for item in items {
                mask_strings(item, changed);
            }
        }
        Json::Bool(_) | Json::Number(_) | Json::Null => {}
    }
}

pub(super) fn masked_content(bytes: &[u8]) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<Json>(bytes) else {
        let text = String::from_utf8_lossy(bytes);
        if text.contains("key=") {
            return mask_keys(&text).into_bytes();
        }
        return bytes.to_vec();
    };
    let mut changed = false;
    mask_strings(&mut value, &mut changed);
    if !changed {
        return bytes.to_vec();
    }
    serde_json::to_vec(&value).unwrap_or_else(|_source| REDACTED.as_bytes().to_vec())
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
