use std::collections::BTreeMap;

use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, header};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_contracts::cache::RealtimeRequestBodyCache;
use betterlite_core::api::request_body::{
    MediaTypeKind, ParsedBody, RequestBodyInput, classify_media_type, form_body,
};
use betterlite_core::api::request_form::values::PartValue;
use form_urlencoded::Serializer;

use crate::auth::auth_headers::lowercased_headers;
use crate::multipart_parts::charset::decode_part;
use crate::multipart_parts::disposition::disposition_param_bytes;
use crate::request_form::decode_request_form;

pub struct SyntheticBody {
    pub(crate) bytes: Vec<u8>,
    pub(crate) seed_request_body: bool,
}

#[must_use]
pub fn websocket_synthetic_body(headers: &HeaderMap, model: Option<&str>) -> SyntheticBody {
    let Some(content_type_value) = headers.get(header::CONTENT_TYPE) else {
        return SyntheticBody {
            bytes: RealtimeRequestBodyCache::new().body(model),
            seed_request_body: false,
        };
    };
    let content_type = latin1_text(content_type_value);
    if classify_media_type(&content_type) != MediaTypeKind::Form {
        return SyntheticBody {
            bytes: RealtimeRequestBodyCache::new().body(model),
            seed_request_body: false,
        };
    }
    let Some(bytes) = form_encoded_body(&content_type, model.unwrap_or_default()) else {
        return SyntheticBody {
            bytes: RealtimeRequestBodyCache::new().body(model),
            seed_request_body: true,
        };
    };
    SyntheticBody {
        bytes,
        seed_request_body: true,
    }
}

#[must_use]
pub(crate) fn seeded_request_body(
    parts: &Parts,
    body: &[u8],
    model: Option<&str>,
) -> RequestBodyInput {
    let fields = BTreeMap::from([("model".to_owned(), model.unwrap_or_default().to_owned())]);
    let cached_body = form_body(&fields).ok().map(ParsedBody::from_client_body);
    RequestBodyInput {
        method: parts.method.to_string(),
        route_path: parts.uri.path().to_owned(),
        headers: lowercased_headers(&parts.headers),
        query_params: BTreeMap::new(),
        body: body.to_vec(),
        client_requested_model: model.map(str::to_owned),
        cached_body,
        form_fields: None,
    }
}

#[must_use]
fn latin1_text(value: &HeaderValue) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| char::from(*byte))
        .collect()
}

#[must_use]
fn form_encoded_body(content_type: &str, model: &str) -> Option<Vec<u8>> {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let body = match media_type.as_str() {
        "application/x-www-form-urlencoded" => urlencoded_body(model),
        "multipart/form-data" => multipart_body(content_type, model)?,
        _other => return None,
    };
    let Ok(parts) = decode_request_form(&body, content_type.as_bytes(), &ApiLimits::default())
    else {
        return None;
    };
    let [part] = parts.items.as_slice() else {
        return None;
    };
    (part.name == "model" && matches!(&part.value, PartValue::Text(text) if text == model))
        .then_some(body)
}

#[must_use]
fn urlencoded_body(model: &str) -> Vec<u8> {
    Serializer::new(String::new())
        .append_pair("model", model)
        .finish()
        .into_bytes()
}

#[must_use]
fn multipart_body(content_type: &str, model: &str) -> Option<Vec<u8>> {
    let boundary_bytes = disposition_param_bytes(content_type.as_bytes(), "boundary")
        .filter(|value| !value.is_empty())?;
    let boundary = String::from_utf8(boundary_bytes).ok()?;
    let charset = disposition_param_bytes(content_type.as_bytes(), "charset")
        .map_or_else(|| "utf-8".to_owned(), |value| decode_part(&value, "latin1"));
    let mut data = model.as_bytes().to_vec();
    if decode_part(&data, &charset) != model {
        let latin1 = model
            .chars()
            .map(u32::from)
            .map(|code| u8::try_from(code).ok())
            .collect::<Option<Vec<u8>>>()?;
        if decode_part(&latin1, &charset) != model {
            return None;
        }
        data = latin1;
    }
    let mut body =
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n")
            .into_bytes();
    body.extend_from_slice(&data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Some(body)
}
