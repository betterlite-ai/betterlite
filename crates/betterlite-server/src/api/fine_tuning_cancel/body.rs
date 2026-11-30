use std::collections::BTreeMap;

use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_config::sections::request_body::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{
    ParsedJson, RequestBodyError, RequestBodyInput, parse_json_bytes,
};
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::reply;
use crate::api::request_body::read_request_body;

// request.json()'s two outcomes for the cancel handler: an object to query, or a value .get cannot reach
pub(super) enum RequestJson {
    Object(JsonMap),
    NonObject(&'static str),
}

// B1100's read names the media type and the size cap; its repair never runs, since request.json() does not repair
pub(super) fn request_json(
    parts: &Parts,
    bytes: &[u8],
    settings: &Settings,
    limits: &ApiLimits,
) -> Result<RequestJson, Response> {
    let input = RequestBodyInput {
        method: parts.method.as_str().to_owned(),
        route_path: parts.uri.path().to_owned(),
        headers: headers(&parts.headers),
        // the cancel route advertises a provider query parameter and never reads it
        query_params: BTreeMap::new(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    };
    match read_request_body(&input, settings, limits) {
        Ok(result) => Ok(match result.raw_json_body(&input) {
            Some(raw) => parsed(raw),
            None => RequestJson::Object(JsonMap::new()),
        }),
        Err(RequestBodyError::Limit(error)) => {
            Err(reply::body_error(&RequestBodyError::Limit(error)))
        }
        Err(
            RequestBodyError::InvalidJson
            | RequestBodyError::NotAnObject
            | RequestBodyError::UndecodedForm
            | RequestBodyError::InvalidFormMetadata,
        ) => Ok(parsed(&input.body)),
    }
}

// a strict parse: only a body that really is a non-object makes .get raise, a malformed one becomes {}
fn parsed(raw: &[u8]) -> RequestJson {
    match parse_json_bytes(raw) {
        ParsedJson::Object(object) => RequestJson::Object(object.into_iter().collect()),
        ParsedJson::NotObject => RequestJson::NonObject(non_object_kind(raw)),
        ParsedJson::Invalid => RequestJson::Object(JsonMap::new()),
    }
}

// the Python type name AttributeError prints for the parsed value
fn non_object_kind(raw: &[u8]) -> &'static str {
    match serde_json::from_slice::<JsonValue>(raw) {
        Ok(JsonValue::Null) => "NoneType",
        Ok(JsonValue::Bool(_)) => "bool",
        Ok(JsonValue::Number(number)) => number_kind(&number),
        Ok(JsonValue::String(_)) => "str",
        Ok(JsonValue::Array(_)) => "list",
        Ok(JsonValue::Object(_)) => "dict",
        Err(_invalid) => "NoneType",
    }
}

fn number_kind(number: &serde_json::Number) -> &'static str {
    if number.to_string().contains(['.', 'e', 'E']) {
        "float"
    } else {
        "int"
    }
}

fn headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_ascii_lowercase(), text.to_owned()))
        })
        .collect()
}
