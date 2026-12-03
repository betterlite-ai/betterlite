use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::batch_list_route::BatchListRouteError;
use betterlite_core::api::batch_list_route::limit::BatchListLimitError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use serde::Serialize;
use std::collections::BTreeMap;

pub(super) fn typed_input_failure(error: &BatchListRouteError) -> Response {
    match error {
        BatchListRouteError::FieldType { .. } => {
            validation_failure("body", error.param(), "string_type", &error.to_string())
        }
    }
}
pub(super) fn limit_failure(error: &BatchListLimitError) -> Response {
    proxy_failure(
        "invalid_request_error",
        Some("limit"),
        "400",
        &error.to_string(),
    )
}
pub(super) fn body_failure(error: &RequestBodyError) -> Response {
    let facts = error.facts();
    let status = StatusCode::from_u16(facts.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let error_body = ProxyErrorBody {
        message: error.to_string(),
        error_type: facts.error_type.to_owned(),
        param: Some(facts.param.to_owned()),
        code: facts.code.to_owned(),
        provider_specific_fields: BTreeMap::default(),
    };
    (status, Json(ProxyErrorEnvelope { error: error_body })).into_response()
}
pub(super) fn validation_failure(
    location: &str,
    parameter: &str,
    kind: &str,
    message: &str,
) -> Response {
    let mut response = Json(DetailErrors {
        detail: vec![ValidationIssue {
            loc: vec![location.to_owned(), parameter.to_owned()],
            msg: message.to_owned(),
            kind: kind.to_owned(),
        }],
    })
    .into_response();
    *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    response
}
pub(super) fn no_router_failure() -> Response {
    proxy_failure(
        "internal_server_error",
        None,
        "500",
        "No LLM router configured",
    )
}
pub(super) fn model_failure(model: &str) -> Response {
    let error = ProxyModelNotFoundError::new("batch listing", model, false);
    let status = StatusCode::BAD_REQUEST;
    let code = status.as_u16().to_string();
    proxy_failure("internal_server_error", None, &code, &error.to_string())
}
pub(super) fn proxy_failure(
    error_type: &str,
    param: Option<&str>,
    code: &str,
    message: &str,
) -> Response {
    let exception = proxy_exception(error_type, param, code, message);
    let status = status_from_code(&exception.code);
    (
        status,
        Json(ProxyErrorEnvelope {
            error: exception.to_body(),
        }),
    )
        .into_response()
}
fn proxy_exception(
    error_type: &str,
    param: Option<&str>,
    code: &str,
    message: &str,
) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: error_type.to_owned(),
        param: param.map(str::to_owned),
        code: ExceptionCode::Text(code.to_owned()),
        headers: BTreeMap::default(),
        openai_code: None,
        provider_specific_fields: BTreeMap::default(),
    })
}
pub(super) fn status_from_code(code: &str) -> StatusCode {
    code.parse::<u16>()
        .ok()
        .and_then(|value| StatusCode::from_u16(value).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(Serialize)]
pub(super) struct ProxyErrorEnvelope {
    pub(super) error: ProxyErrorBody,
}
#[derive(Serialize)]
struct DetailErrors {
    detail: Vec<ValidationIssue>,
}
#[derive(Serialize)]
struct ValidationIssue {
    loc: Vec<String>,
    msg: String,
    #[serde(rename = "type")]
    kind: String,
}
