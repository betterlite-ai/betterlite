use super::calls::{AudioFailure, CALL_ID_HEADER, call_id_headers, with_call_id};
use axum::Json;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::request_form::file_size::UploadErrorFacts;
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use serde::Serialize;
use std::collections::BTreeMap;
pub(super) fn exception_response(exception: &ProxyException, include_call_id: bool) -> Response {
    let body = ErrorBody {
        body: exception.to_body(),
        litellm_call_id: error_body_call_id(
            include_call_id,
            exception.headers.get(CALL_ID_HEADER).map(String::as_str),
        )
        .map(str::to_owned),
    };
    let status = exception
        .code
        .parse::<u16>()
        .ok()
        .and_then(|value| StatusCode::from_u16(value).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, Json(ErrorEnvelope { error: body })).into_response();
    copy_headers(response.headers_mut(), &exception.headers);
    response
}
pub(super) fn speech_failure(
    failure: AudioFailure,
    call_id: &str,
    include_call_id: bool,
) -> Response {
    match failure {
        AudioFailure::Proxy(exception) | AudioFailure::Other(exception) => {
            exception_response(&with_call_id(exception, call_id), include_call_id)
        }
        AudioFailure::Http {
            status,
            detail,
            headers,
        } => detail_response(status, detail, &headers, call_id),
        AudioFailure::Refused { facts, message } => {
            refused(facts, message, call_id, include_call_id)
        }
    }
}
pub(super) fn transcription_failure(
    failure: AudioFailure,
    call_id: &str,
    include_call_id: bool,
) -> Response {
    match failure {
        AudioFailure::Http { status, detail, .. } => {
            exception_response(&http_exception(status, detail, call_id), include_call_id)
        }
        AudioFailure::Proxy(original) => {
            exception_response(&rewrapped(original, call_id), include_call_id)
        }
        AudioFailure::Other(exception) => {
            exception_response(&with_call_id(exception, call_id), include_call_id)
        }
        AudioFailure::Refused { facts, message } => {
            refused(facts, message, call_id, include_call_id)
        }
    }
}
fn http_exception(status: u16, detail: String, call_id: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: detail,
        error_type: String::from("None"),
        param: Some(String::from("None")),
        code: ExceptionCode::Status(i64::from(status)),
        headers: call_id_headers(call_id),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
fn rewrapped(original: ProxyException, call_id: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: original.message,
        error_type: original.error_type,
        param: original.param,
        code: ExceptionCode::Status(500),
        headers: call_id_headers(call_id),
        openai_code: original.openai_code,
        provider_specific_fields: original.provider_specific_fields,
    })
}
fn detail_response(status: u16, detail: String, headers: &HeaderMap, call_id: &str) -> Response {
    let mut response = (status_code(status), Json(DetailBody { detail })).into_response();
    response
        .headers_mut()
        .insert(header_name(CALL_ID_HEADER), header_text(call_id));
    response.headers_mut().extend(headers.clone());
    response
}
pub(super) fn refused(
    facts: UploadErrorFacts,
    message: String,
    call_id: &str,
    include_call_id: bool,
) -> Response {
    let body = ErrorBody {
        body: ProxyErrorBody {
            message,
            error_type: facts.error_type.to_owned(),
            param: Some(facts.param.to_owned()),
            code: facts.code.to_owned(),
            provider_specific_fields: BTreeMap::new(),
        },
        litellm_call_id: error_body_call_id(include_call_id, Some(call_id)).map(str::to_owned),
    };
    let mut response = (
        status_code(facts.status),
        Json(ErrorEnvelope { error: body }),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header_name(CALL_ID_HEADER), header_text(call_id));
    response
}
fn status_code(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}
fn header_name(name: &str) -> HeaderName {
    HeaderName::from_bytes(name.as_bytes()).unwrap_or(HeaderName::from_static(CALL_ID_HEADER))
}
fn header_text(text: &str) -> HeaderValue {
    HeaderValue::from_str(text).unwrap_or_else(|_error| HeaderValue::from_static(""))
}
fn copy_headers(target: &mut HeaderMap, headers: &BTreeMap<String, String>) {
    for (name, value) in headers {
        let Ok(parsed_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(parsed_value) = HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        target.insert(parsed_name, parsed_value);
    }
}
#[derive(Serialize)]
struct ErrorBody {
    #[serde(flatten)]
    body: ProxyErrorBody,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_call_id: Option<String>,
}
#[derive(Serialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}
#[derive(Serialize)]
struct DetailBody {
    detail: String,
}
