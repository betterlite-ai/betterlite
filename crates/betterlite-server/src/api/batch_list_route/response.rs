use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::batch_list_route::BatchListRouteError;
use betterlite_core::api::batch_list_route::limit::BatchListLimitError;
use serde::Serialize;

pub(super) fn typed_input_failure(error: &BatchListRouteError) -> Response {
    match error {
        BatchListRouteError::FieldType { .. } => {
            validation_failure("body", error.param(), "string_type", &error.to_string())
        }
    }
}

pub(super) fn limit_failure(error: &BatchListLimitError) -> Response {
    proxy_failure(
        400,
        "invalid_request_error",
        "limit",
        "400",
        &error.to_string(),
    )
}

pub(super) fn validation_failure(
    location: &str,
    parameter: &str,
    kind: &str,
    message: &str,
) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(DetailErrors {
            detail: vec![ValidationIssue {
                loc: vec![location.to_owned(), parameter.to_owned()],
                msg: message.to_owned(),
                kind: kind.to_owned(),
            }],
        }),
    )
        .into_response()
}

pub(super) fn no_router_failure() -> Response {
    proxy_failure(
        500,
        "internal_server_error",
        "None",
        "500",
        "No LLM router configured",
    )
}

pub(super) enum ModelFailure {
    NotFound,
    Unsupported,
}

pub(super) fn model_failure(model: &str, failure: ModelFailure) -> Response {
    let (status, error_type, message) = match failure {
        ModelFailure::NotFound => (404, "model_not_found", format!("model '{model}' not found")),
        ModelFailure::Unsupported => (
            400,
            "bad_request",
            format!("batch listing is not supported for model '{model}'"),
        ),
    };
    proxy_failure(status, error_type, "None", &status.to_string(), &message)
}

fn proxy_failure(
    status: u16,
    error_type: &str,
    param: &str,
    code: &str,
    message: &str,
) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(ProxyError {
            error: ProxyErrorFields {
                message: message.to_owned(),
                error_type: error_type.to_owned(),
                param: param.to_owned(),
                code: code.to_owned(),
            },
        }),
    )
        .into_response()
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

#[derive(Serialize)]
struct ProxyError {
    error: ProxyErrorFields,
}

#[derive(Serialize)]
struct ProxyErrorFields {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: String,
    code: String,
}
