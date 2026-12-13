use std::collections::BTreeMap;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_create_read::error::CreateReadError;
use betterlite_core::api::vector_store_http_write::error::WriteError;
use betterlite_core::api::vector_store_read::error::{
    VectorStoreReadError, VectorStoreReadFailure,
};
use betterlite_core::api::vector_store_write::error::{
    VectorStoreWriteError, VectorStoreWriteFailure,
};
use betterlite_error::envelope::{WireField, allowed_response_headers};
use betterlite_error::error::ErrorClass;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_models::decisions::Json as Field;
use betterlite_openai::openai_base_config::Object;
use thiserror::Error;

use super::Call;
use crate::api::response_tail::{finish_body, header_cost, header_input, logging_view};
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::ProxyFailure;
use crate::pre_call_step::PreCallOutput;

#[derive(Debug, Error)]
pub(super) enum Failure {
    #[error("vector_store_id must be a string")]
    MissingId,
    #[error("provider resolution is unavailable")]
    Unavailable,
    #[error(transparent)]
    Read(#[from] VectorStoreReadFailure),
    #[error(transparent)]
    Write(#[from] VectorStoreWriteFailure),
}

pub(super) fn respond(
    call: &Call<'_>,
    prepared: &PreCallOutput,
    result: Result<Field, Failure>,
) -> Response {
    let value = match result {
        Ok(value) => value,
        Err(Failure::MissingId) => return detail_response(400, &Failure::MissingId.to_string()),
        Err(Failure::Unavailable) => return internal_error(),
        Err(Failure::Read(error)) => {
            let mut headers = BTreeMap::new();
            if let VectorStoreReadError::Read(CreateReadError::Write(source)) = &error.error {
                headers = provider_headers(source);
            }
            return exception(call, prepared, &error.class, headers);
        }
        Err(Failure::Write(error)) => {
            let mut headers = BTreeMap::new();
            if let VectorStoreWriteError::Write(source) = &error.error {
                headers = provider_headers(source);
            }
            return exception(call, prepared, &error.class, headers);
        }
    };
    success(call, prepared, value)
}

fn success(call: &Call<'_>, prepared: &PreCallOutput, value: Field) -> Response {
    let Ok(mut body) = serde_json::to_value(value) else {
        return internal_error();
    };
    let Ok((log, request)) = logging_view(prepared) else {
        return internal_error();
    };
    let Ok(key) = KeyHeaderView::from_key(call.key) else {
        return internal_error();
    };
    let empty = Object::new();
    let hidden = body
        .get("_hidden_params")
        .and_then(JsonValue::as_object)
        .unwrap_or(&empty);
    let cost = header_cost(hidden, &prepared.data).unwrap_or_else(|| JsonValue::from("0.0"));
    let mut input = header_input(
        key,
        Some(&prepared.logging.litellm_call_id),
        hidden,
        &request,
        Some(cost),
    );
    input.version.clone_from(&call.state.version);
    input.logging = Some(log);
    if let Some(fields) = body.as_object_mut() {
        finish_body(fields, &prepared.data);
    }
    (
        custom_headers(&input, call.state.server.config.sections.detailed_timing),
        Json(body),
    )
        .into_response()
}

fn provider_headers(source: &WriteError) -> BTreeMap<String, String> {
    let WriteError::Provider(provider) = source else {
        return BTreeMap::new();
    };
    let mut raw = BTreeMap::new();
    for (name, value) in &provider.headers {
        if let Field::Text(text) = value {
            raw.insert(name.to_ascii_lowercase(), text.clone());
        }
    }
    let mut headers = allowed_response_headers(&BTreeMap::new(), &raw);
    if let Some(retry) = raw.remove("retry-after") {
        headers.insert("retry-after".to_owned(), retry);
    }
    headers
}

pub(super) fn text(field: WireField) -> Option<String> {
    match field {
        WireField::Text(value) if value != "None" => Some(value),
        WireField::Missing(_) | WireField::Null | WireField::Text(_) => None,
    }
}

fn exception(
    call: &Call<'_>,
    prepared: &PreCallOutput,
    class: &ErrorClass,
    mut headers: BTreeMap<String, String>,
) -> Response {
    let facts = class.metadata();
    let status = if (400..=599).contains(&facts.status_code) {
        facts.status_code
    } else {
        500
    };
    let key = KeyHeaderView::from_key(call.key).unwrap_or_default();
    let mut input = header_input(
        key,
        Some(&prepared.logging.litellm_call_id),
        &Object::new(),
        &Object::new(),
        Some(JsonValue::from(0_i64)),
    );
    input.version.clone_from(&call.state.version);
    input.read_timing_from_logging = false;
    let custom = custom_headers(&input, call.state.server.config.sections.detailed_timing);
    for (name, value) in &custom {
        if let Ok(value_text) = value.to_str() {
            headers.insert(name.to_string(), value_text.to_owned());
        }
    }
    let error = ProxyException::new(ProxyExceptionInit {
        message: "the vector store provider request failed".to_owned(),
        code: ExceptionCode::Status(i64::from(status)),
        error_type: text(facts.error_type)
            .unwrap_or_else(|| openai_error_type_for(status).to_owned()),
        param: text(facts.param),
        headers,
        openai_code: facts.openai_code,
        provider_specific_fields: BTreeMap::new(),
    });
    proxy_exception_response(
        call.state.error_request(call.request),
        ProxyFailure::Exception(&error),
    )
}
