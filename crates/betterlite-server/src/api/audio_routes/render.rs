use super::calls::{AudioCallType, AudioFailure, CALL_ID_HEADER, HttpFailure, generic_failure};
use axum::Json;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::request_form::file_size::UploadErrorFacts;
use betterlite_error::envelope::DetailBody;
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_redact::structured::Payload;
use serde::Serialize;
use std::collections::BTreeMap;
pub(super) fn exception_response(exception: &ProxyException, include_call_id: bool) -> Response {
    let body = ErrorBody {
        body: NullableError {
            message: &exception.message,
            error_type: Some(exception.error_type.as_str()).filter(|value| !value.is_empty()),
            param: exception.param.as_deref(),
            code: &exception.code,
            provider_specific_fields: &exception.provider_specific_fields,
        },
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
pub(super) fn failure(
    call_type: AudioCallType,
    failure: AudioFailure,
    call_id: &str,
    include_call_id: bool,
) -> Response {
    match failure {
        AudioFailure::Http(http) => match call_type {
            AudioCallType::Speech => detail_response(&http, call_id, &http.detail),
            AudioCallType::Transcription => exception_response(
                &with_call_id(
                    *generic_failure(http.detail.clone(), None, None, Some(http.status), None),
                    call_id,
                ),
                include_call_id,
            ),
        },
        AudioFailure::Proxy(exception) => match call_type {
            AudioCallType::Speech => {
                exception_response(&with_call_id(*exception, call_id), include_call_id)
            }
            AudioCallType::Transcription => {
                exception_response(&rewrapped(*exception, call_id), include_call_id)
            }
        },
        AudioFailure::Other(exception) => {
            exception_response(&with_call_id(*exception, call_id), include_call_id)
        }
    }
}
fn rewrapped(original: ProxyException, call_id: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: original.message,
        error_type: original.error_type,
        param: original.param,
        code: ExceptionCode::Status(500),
        headers: BTreeMap::from([(String::from(CALL_ID_HEADER), call_id.to_owned())]),
        openai_code: original.openai_code,
        provider_specific_fields: original.provider_specific_fields,
    })
}
pub(super) fn detail_response<Detail>(http: &HttpFailure, call_id: &str, detail: Detail) -> Response
where
    Detail: Serialize,
{
    let mut response = (
        StatusCode::from_u16(http.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(DetailBody { detail }),
    )
        .into_response();
    insert_call_id(&mut response, call_id);
    response.headers_mut().extend(http.headers.clone());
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
        StatusCode::from_u16(facts.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(ErrorEnvelope { error: body }),
    )
        .into_response();
    insert_call_id(&mut response, call_id);
    response
}
fn insert_call_id(response: &mut Response, call_id: &str) {
    response.headers_mut().insert(
        HeaderName::from_static(CALL_ID_HEADER),
        HeaderValue::from_str(call_id).unwrap_or_else(|_error| HeaderValue::from_static("")),
    );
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
struct NullableError<'error> {
    message: &'error str,
    #[serde(rename = "type")]
    error_type: Option<&'error str>,
    param: Option<&'error str>,
    code: &'error str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    provider_specific_fields: &'error BTreeMap<String, Payload>,
}
#[derive(Serialize)]
struct ErrorBody<B> {
    #[serde(flatten)]
    body: B,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_call_id: Option<String>,
}
#[derive(Serialize)]
struct ErrorEnvelope<B> {
    error: ErrorBody<B>,
}

fn with_call_id(mut exception: ProxyException, call_id: &str) -> ProxyException {
    exception
        .headers
        .entry(String::from(CALL_ID_HEADER))
        .or_insert_with(|| call_id.to_owned());
    exception
}
