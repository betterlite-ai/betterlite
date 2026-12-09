use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_server_management::key_block::error::KeyBlockError;
use indexmap::IndexMap;

use super::deps::KeyBlockState;
use crate::error_body::denial_response;
use crate::error_handlers::handlers::http_exception_response;
use crate::error_handlers::request::{ErrorRequest, HttpException};
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};

// the exception class LiteLLM's FastAPI handlers read, with the status its code carries
#[cfg_attr(test, mutants::skip)]
pub(super) fn facts(error: &KeyBlockError) -> ExceptionFacts {
    if let Some(exception) = error.proxy_exception() {
        return failure_facts(
            "ProxyException",
            exception.message,
            exception.code.parse::<u16>().ok(),
        );
    }
    if let Some((status, _object)) = error.http() {
        return failure_facts("HTTPException", error.to_string(), Some(status));
    }
    failure_facts("Exception", error.to_string(), None)
}

// openai_exception_handler, http_exception_handler and otel_unhandled_exception_handler, in that order
#[cfg_attr(test, mutants::skip)]
pub(super) fn failure_response(
    state: &KeyBlockState,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    error: &KeyBlockError,
) -> Response {
    if let Some(exception) = error.proxy_exception() {
        return denial_response(&exception);
    }
    if let Some((status, object)) = error.http() {
        let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let exception = HttpException {
            status: status_code,
            detail: detail_of(error.to_string().as_str(), object),
            headers: HeaderMap::new(),
        };
        return http_exception_response(error_request(state, method, path, headers), &exception);
    }
    let message = error.to_string();
    let failure = UnhandledFailure {
        exception_type: "Exception",
        message: message.as_str(),
        cause: Some(error),
    };
    unhandled_error_response(error_request(state, method, path, headers), &failure)
}

// FastAPI writes {"detail": {"error": text}} for a dict detail and {"detail": text} for a string
#[cfg_attr(test, mutants::skip)]
fn detail_of(message: &str, object: bool) -> DecisionJson {
    if object {
        return DecisionJson::Object(IndexMap::from([(
            String::from("error"),
            DecisionJson::Text(message.to_owned()),
        )]));
    }
    DecisionJson::Text(message.to_owned())
}

// the request facts the local exception handlers read, the same ones FastAPI's handlers read
#[cfg_attr(test, mutants::skip)]
fn error_request<'request>(
    state: &'request KeyBlockState,
    method: &'request Method,
    path: &'request str,
    headers: &'request HeaderMap,
) -> ErrorRequest<'request> {
    ErrorRequest {
        method,
        path,
        headers,
        span: None,
        span_logger: None,
        otel_v2: false,
        notices: state.notices.as_ref(),
        include_call_id_in_error_body: state.include_call_id_in_error_body,
    }
}
