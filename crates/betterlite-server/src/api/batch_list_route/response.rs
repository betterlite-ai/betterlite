use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::batch_list_route::BatchListRouteError;
use betterlite_core::api::batch_list_route::limit::BatchListLimitError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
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
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        Some("limit"),
        "400",
        &error.to_string(),
    )
}

pub(super) fn body_failure(error: &RequestBodyError) -> Response {
    let facts = error.facts();
    let status = StatusCode::from_u16(facts.status).unwrap_or(StatusCode::BAD_REQUEST);
    proxy_failure(
        status,
        facts.error_type,
        Some(facts.param),
        facts.code,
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
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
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
        ModelFailure::NotFound => {
            let error = ProxyModelNotFoundError::new("batch listing", model, false);
            (
                StatusCode::BAD_REQUEST,
                "internal_server_error",
                error.to_string(),
            )
        }
        ModelFailure::Unsupported => (
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!("batch listing is not supported for model '{model}'"),
        ),
    };
    let code = status.as_u16().to_string();
    proxy_failure(status, error_type, None, &code, &message)
}

pub(super) fn proxy_failure(
    status: StatusCode,
    error_type: &str,
    param: Option<&str>,
    code: &str,
    message: &str,
) -> Response {
    ProxyErrorEnvelope {
        status,
        error: ProxyErrorBody {
            message: message.to_owned(),
            error_type: error_type.to_owned(),
            param: param.map(str::to_owned),
            code: code.to_owned(),
            provider_specific_fields: BTreeMap::new(),
        },
    }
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

pub(super) struct ProxyErrorEnvelope {
    pub(super) status: StatusCode,
    pub(super) error: ProxyErrorBody,
}

impl IntoResponse for ProxyErrorEnvelope {
    fn into_response(self) -> Response {
        let Self { status, error } = self;
        (status, Json(ProxyErrorBodyEnvelope { error })).into_response()
    }
}

#[derive(Serialize)]
struct ProxyErrorBodyEnvelope {
    error: ProxyErrorBody,
}
