use std::mem;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::request_body::{
    DecodedJson, JsonObject, RequestBodyError, RequestBodyInput,
};
use betterlite_core::api::request_form::values::{FormFields, FormValue};

use super::request::{content_type, header_pairs};
use crate::api::request_body::read_request_body;
use crate::api::request_form::{RequestFormBody, get_request_body};
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::passthrough_route_helpers::body::BodyReadError;
use crate::state::ServerState;

// get_request_body: a POST with a JSON or form body gives the parsed map, and every other method reads nothing
pub(super) async fn route_body(request: &mut Request) -> Result<JsonObject, BodyReadError> {
    if request.method().as_str() != "POST" {
        return Ok(JsonObject::new());
    }
    let bytes = restored_body(request).await?;
    let content = content_type(request);
    let form = get_request_body("POST", &content, &bytes, &ApiLimits::default())
        .map_err(BodyReadError::Form)?;
    match form {
        RequestFormBody::Empty => Ok(JsonObject::new()),
        RequestFormBody::Json(DecodedJson::Parsed { body, .. }) => Ok(body),
        RequestFormBody::Json(DecodedJson::Unreadable(error)) => {
            tracing::error!(%error, "Unexpected error reading request body, dropping it");
            Ok(JsonObject::new())
        }
        RequestFormBody::Form(fields) => Ok(form_body_object(&fields)),
    }
}

// B1100's body read as the map the gigachat router record and the watsonx stream check read
pub(super) async fn request_data(request: &mut Request) -> Result<JsonObject, BodyReadError> {
    let cached = request
        .extensions()
        .get::<RequestBodyInput>()
        .cloned()
        .filter(|input| input.cached_body.is_some());
    if let Some(input) = cached {
        return data_from(request, &input);
    }
    let bytes = restored_body(request).await?;
    let input = body_input(request, &bytes);
    data_from(request, &input)
}

fn data_from(request: &Request, input: &RequestBodyInput) -> Result<JsonObject, BodyReadError> {
    let settings = request
        .extensions()
        .get::<Arc<ServerState>>()
        .map_or_else(RequestBodySettings::default, |state| {
            state.config.sections.request_body
        });
    let result = read_request_body(input, &settings, &ApiLimits::default())?;
    Ok(result.body)
}

// get_form_data: B1101's form read over a body that is put back for the relay that follows
pub(super) async fn request_form_body(request: &mut Request) -> Result<FormFields, BodyReadError> {
    let bytes = restored_body(request).await?;
    let content = content_type(request);
    let form = get_request_body("POST", &content, &bytes, &ApiLimits::default())
        .map_err(BodyReadError::Form)?;
    match form {
        RequestFormBody::Form(fields) => Ok(fields),
        RequestFormBody::Empty | RequestFormBody::Json(_) => Ok(FormFields::new()),
    }
}

pub(super) fn form_body_object(fields: &FormFields) -> JsonObject {
    let mut object = JsonObject::new();
    for (name, value) in fields {
        object.insert(name.clone(), form_value(value));
    }
    object
}

// get_form_data lifts the fields a form decoder yields into the JSON shape a truthiness check reads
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

// each reader restores the body, because the pass-through relay reads it again
async fn restored_body(request: &mut Request) -> Result<Bytes, BodyReadError> {
    let limit = max_body_bytes(request);
    let stream = mem::take(request.body_mut());
    let bytes = read_body(stream, limit)
        .await
        .map_err(|error| buffer_error(error, limit))?;
    *request.body_mut() = Body::from(bytes.clone());
    Ok(bytes)
}

fn body_input(request: &Request, bytes: &[u8]) -> RequestBodyInput {
    RequestBodyInput {
        method: request.method().as_str().to_owned(),
        route_path: request.uri().path().to_owned(),
        headers: header_pairs(request.headers()).into_iter().collect(),
        query_params: query_parameters(request.uri().query())
            .into_iter()
            .collect(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    }
}

fn buffer_error(error: BufferError, limit: usize) -> BodyReadError {
    match error {
        BufferError::TooLarge { observed } => {
            BodyReadError::Json(RequestBodyError::Limit(ApiLimitError::JsonTooLarge {
                observed,
                limit,
            }))
        }
        BufferError::Unreadable(source) => BodyReadError::Unreadable(source.to_string()),
    }
}
