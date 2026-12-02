use std::collections::BTreeMap;

use axum::Json as AxumJson;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_anthropic::api::messages_errors::AnthropicExceptionMapping;
use betterlite_anthropic::api::messages_errors::fields::Fields;
use betterlite_anthropic::api::messages_errors::wire::{
    ErrorField, ErrorRecord, ObjectField, TextField,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField, error_body_call_id};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde_json::value::to_raw_value;

use super::CALL_ID_HEADER;
use super::diagnostics::MessagesDiagnostics;
use crate::api::anthropic_messages_routes::state::MessagesSettings;
use crate::request_error_span::exception_facts;
use crate::sse_error_frames::{SseFailure, sse_error_payload};

fn json_status(code: &str) -> u16 {
    if code.is_empty() || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return 500;
    }
    code.parse().unwrap_or(500)
}

// _anthropic_error_json_response: the envelope, the augmented error detail and the exception's headers
pub(crate) fn json_answer(
    exception: &ProxyException,
    class_name: &str,
    request_id: Option<&str>,
    settings: &MessagesSettings,
) -> Response {
    let status = json_status(&exception.code);
    let facts = exception_facts(class_name, exception);
    settings.diagnostics.close_error_span(status, &facts);
    let Ok(mut record) = AnthropicExceptionMapping::transform_to_anthropic_error(
        status,
        &exception.message,
        request_id,
        settings.wire_limits,
    ) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let body_call_id = error_body_call_id(
        settings.include_call_id_in_error_body,
        exception.headers.get(CALL_ID_HEADER).map(String::as_str),
    );
    if attach_error_detail(
        &mut record,
        &exception.provider_specific_fields,
        body_call_id,
    )
    .is_err()
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    }
    with_headers(status, &record, &exception.headers)
}

fn attach_error_detail(
    record: &mut ErrorRecord,
    provider: &BTreeMap<String, JsonValue>,
    call_id: Option<&str>,
) -> Result<(), serde_json::Error> {
    let ErrorField::Known(error) = &mut record.head.error else {
        return Ok(());
    };
    let mut changed = false;
    if !provider.is_empty() {
        let fields: Fields = provider
            .iter()
            .map(|(name, value)| Ok((name.clone(), to_raw_value(value)?)))
            .collect::<Result<_, serde_json::Error>>()?;
        error.head.provider_specific_fields = ObjectField::Known(fields);
        error.fields.insert(
            "provider_specific_fields".to_owned(),
            to_raw_value(provider)?,
        );
        changed = true;
    }
    if let Some(identifier) = call_id {
        error.head.litellm_call_id = TextField::Known(identifier.to_owned());
        error
            .fields
            .insert("litellm_call_id".to_owned(), to_raw_value(identifier)?);
        changed = true;
    }
    if changed {
        record
            .fields
            .insert("error".to_owned(), to_raw_value(error)?);
    }
    Ok(())
}

// The context branch's answer: the Anthropic shape at the error's own status and no headers
pub(crate) fn context_answer(
    status: u16,
    message: &str,
    request_id: Option<&str>,
    settings: &MessagesSettings,
) -> Response {
    let Ok(record) = AnthropicExceptionMapping::transform_to_anthropic_error(
        status,
        message,
        request_id,
        settings.wire_limits,
    ) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, AxumJson(&record)).into_response()
}

fn with_headers(status: u16, record: &ErrorRecord, headers: &BTreeMap<String, String>) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (code, AxumJson(record)).into_response();
    for (name, value) in headers {
        let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            continue;
        };
        response.headers_mut().insert(header_name, header_value);
    }
    response
}

// The auth dependency's answer for a request that carries no key at all
pub(crate) fn missing_key_response() -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: "Authentication Error, No api key passed in.".to_owned(),
            error_type: WireField::Text("auth_error".to_owned()),
            param: WireField::MISSING,
            code: WireField::Text("401".to_owned()),
        },
    };
    (StatusCode::UNAUTHORIZED, AxumJson(body)).into_response()
}

// The only failure open_sse_before_first_byte can report once the produce future is infallible
pub(crate) fn sse_wrap_failure(failure: &SseFailure) -> Response {
    let (status, error) = sse_error_payload(failure);
    let mut envelope = JsonMap::new();
    envelope.insert(
        "error".to_owned(),
        JsonValue::Object(error.into_iter().collect()),
    );
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, AxumJson(JsonValue::Object(envelope))).into_response()
}
