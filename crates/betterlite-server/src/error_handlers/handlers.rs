use std::collections::BTreeMap;

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_models::decisions::Json as DecisionJson;
use serde::Serialize;

use crate::admin_settings_views::denial::log_model_access_denial;
use crate::list_api::problem::{
    LocPart, ValidationErrorDetail, problem_response, request_validation_problem,
};
use crate::management_envelopes::{MANAGEMENT_V1_PREFIX, ProblemDetail};
use crate::request_error_span::{close_error_span, exception_facts};
use crate::tracing_routes::otlp::otlp_error_response;

use super::request::{ErrorRequest, HttpException, LocationPart, ProxyFailure, ValidationIssue};
use betterlite_logging::logging_metadata::exception::failure_facts;

const CALL_ID_HEADER: &str = "x-litellm-call-id";

// openai_exception_handler: {"error": with_call_id(exc.to_dict(), ..)} at int(exc.code), with exc.headers copied over
#[must_use]
pub fn proxy_exception_response(
    mut request: ErrorRequest<'_>,
    failure: ProxyFailure<'_>,
) -> Response {
    log_model_access_denial(&failure);
    let exception = failure.exception();
    let status = failure_status(&exception.code);
    let headers = response_headers(&exception.headers);
    let facts = exception_facts(failure.class_name(), exception);
    close_error_span(
        &mut request.span,
        request.span_logger,
        request.otel_v2,
        status.as_u16(),
        Some(&facts),
    );
    if let Some(response) = otlp_error_response(
        request.method.as_str(),
        request.path,
        request
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        status,
        &headers,
    ) {
        return response;
    }
    let call_id = exception.headers.get(CALL_ID_HEADER).map(String::as_str);
    let body = ErrorBody {
        body: exception.to_body(),
        litellm_call_id: error_body_call_id(request.include_call_id_in_error_body, call_id)
            .map(str::to_owned),
    };
    let mut response = (status, Json(ErrorEnvelope { error: body })).into_response();
    response.headers_mut().extend(headers);
    response
}

// otlp_http_exception_handler: the OTLP answer closes the span, otherwise Starlette's default answer
#[must_use]
pub fn http_exception_response(
    mut request: ErrorRequest<'_>,
    exception: &HttpException,
) -> Response {
    if let Some(response) = otlp_error_response(
        request.method.as_str(),
        request.path,
        request
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        exception.status,
        &exception.headers,
    ) {
        let facts = failure_facts(
            "HTTPException",
            detail_text(&exception.detail),
            Some(exception.status.as_u16()),
        );
        close_error_span(
            &mut request.span,
            request.span_logger,
            request.otel_v2,
            exception.status.as_u16(),
            Some(&facts),
        );
        return response;
    }
    if !body_allowed(exception.status) {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = exception.status;
        response.headers_mut().extend(exception.headers.clone());
        return response;
    }
    let mut response = (
        exception.status,
        Json(DetailBody {
            detail: &exception.detail,
        }),
    )
        .into_response();
    response.headers_mut().extend(exception.headers.clone());
    response
}

// management_problem_exception_handler
#[must_use]
pub fn management_problem_response(
    mut request: ErrorRequest<'_>,
    problem: &ProblemDetail,
) -> Response {
    let facts = failure_facts(
        "ManagementProblem",
        problem.detail.clone(),
        Some(problem.status),
    );
    close_error_span(
        &mut request.span,
        request.span_logger,
        request.otel_v2,
        problem.status,
        Some(&facts),
    );
    problem_response(problem)
}

// otel_request_validation_exception_handler over the errors public_validation_errors keeps
#[must_use]
pub fn validation_error_response(
    mut request: ErrorRequest<'_>,
    errors: &[ValidationIssue],
) -> Response {
    let message = validation_message(errors);
    if request.path.starts_with(MANAGEMENT_V1_PREFIX) {
        let problem = request_validation_problem(&problem_errors(errors));
        let facts = failure_facts("RequestValidationError", message, Some(problem.status));
        close_error_span(
            &mut request.span,
            request.span_logger,
            request.otel_v2,
            problem.status,
            Some(&facts),
        );
        return problem_response(&problem);
    }
    let facts = failure_facts("RequestValidationError", message, Some(422));
    close_error_span(
        &mut request.span,
        request.span_logger,
        request.otel_v2,
        422,
        Some(&facts),
    );
    if let Some(response) = otlp_error_response(
        request.method.as_str(),
        request.path,
        request
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        StatusCode::UNPROCESSABLE_ENTITY,
        &HeaderMap::new(),
    ) {
        return response;
    }
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail: errors }),
    )
        .into_response()
}

fn failure_status(code: &str) -> StatusCode {
    code.parse::<u16>()
        .ok()
        .and_then(|status| StatusCode::from_u16(status).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn response_headers(source: &BTreeMap<String, String>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, text) in source {
        let Ok(header_name) = HeaderName::try_from(name.as_str()) else {
            tracing::warn!(header = %name, "response header name cannot be forwarded");
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(text) else {
            tracing::warn!(header = %name, "response header value cannot be forwarded");
            continue;
        };
        headers.insert(header_name, header_value);
    }
    headers
}

// is_body_allowed_for_status_code: no body below 200, for 204, 205 or for 304
const fn body_allowed(status: StatusCode) -> bool {
    let code = status.as_u16();
    if code < 200 {
        return false;
    }
    code != 204 && code != 205 && code != 304
}

fn detail_text(detail: &DecisionJson) -> String {
    match detail {
        DecisionJson::Text(text) => text.clone(),
        DecisionJson::Null
        | DecisionJson::Bool(_)
        | DecisionJson::Number(_)
        | DecisionJson::List(_)
        | DecisionJson::Object(_) => String::new(),
    }
}

fn validation_message(errors: &[ValidationIssue]) -> String {
    errors
        .iter()
        .map(|error| error.msg.as_str())
        .collect::<Vec<&str>>()
        .join("; ")
}

fn problem_errors(errors: &[ValidationIssue]) -> Vec<ValidationErrorDetail> {
    errors
        .iter()
        .map(|issue| ValidationErrorDetail {
            error_type: issue.error_type.clone(),
            loc: issue
                .loc
                .iter()
                .map(|part| match part {
                    LocationPart::Field(name) => LocPart::Field(name.clone()),
                    LocationPart::Index(index) => LocPart::Index(*index),
                })
                .collect(),
            msg: issue.msg.clone(),
        })
        .collect()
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
struct DetailBody<'body> {
    detail: &'body DecisionJson,
}

#[derive(Serialize)]
struct ValidationBody<'body> {
    detail: &'body [ValidationIssue],
}
