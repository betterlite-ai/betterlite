use std::collections::BTreeMap;

use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::error_body::denial_response;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use serde::Serialize;

const INTERNAL_SERVER_ERROR: &str = "internal_server_error";
const INTERNAL_MESSAGE: &str = "Internal server error";

// the key's team fields could not be read out of its serialized form
#[derive(Debug, thiserror::Error)]
pub(super) enum CallerFieldsError {
    #[error("the caller's key fields could not be read: {0}")]
    Json(#[source] serde_json::Error),
}

// a search tool denial keeps B749's exception, and a B737 lookup keeps the HTTP answer it carries
#[derive(Debug, thiserror::Error)]
pub(super) enum SearchAuthError {
    #[error(transparent)]
    Denial(#[from] Box<ProxyException>),
    #[error(transparent)]
    Lookup(#[from] TeamLookupError),
}

impl SearchAuthError {
    // the handler's raise sits outside the pipeline's try block, so the answer never passes the exception handler
    pub(super) fn answer(&self) -> Response {
        match self {
            Self::Denial(exception) => denial_response(exception),
            Self::Lookup(error) => lookup_answer(error),
        }
    }
}

// get_team_object's HTTPException: {"error": message} for every status except the writer's 503 text
fn lookup_answer(error: &TeamLookupError) -> Response {
    match error.http() {
        Some((status, Detail::Error)) => {
            let mut detail = JsonObject::new();
            detail.insert("error".to_owned(), Json::Text(error.to_string()));
            detail_response(status, Json::Object(detail))
        }
        Some((status, Detail::Text)) => detail_response(status, Json::Text(error.to_string())),
        None => unhandled_internal(),
    }
}

// Starlette's HTTPException answer: the detail under its own key, at the exception's status
pub(super) fn detail_response(status: u16, detail: Json) -> Response {
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status_code, AxumJson(DetailBody { detail })).into_response()
}

#[derive(Serialize)]
struct DetailBody {
    detail: Json,
}

// otel_unhandled_exception_handler: a failure outside LiteLLM's typed handlers answers this generic 500
pub(super) fn unhandled_internal() -> Response {
    let body = InternalBody {
        error: InternalError {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_SERVER_ERROR,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, AxumJson(body)).into_response()
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalError,
}

#[derive(Serialize)]
struct InternalError {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

// proxy_exception_from_http_exception: the detail text is the message and the status names the type
pub(super) fn http_exception(status: u16, detail: String) -> ProxyException {
    exception_with(status, detail)
}

// _handle_llm_api_exception: a ProxyException is answered as it is; every other hook error becomes one
pub(super) fn exception_from_hook(error: &ProxyHookError) -> ProxyException {
    match error {
        ProxyHookError::Proxy(exception) => exception.as_ref().clone(),
        ProxyHookError::Http { status, detail } => http_exception(*status, detail.clone()),
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => exception_with(*status, message.clone()),
        ProxyHookError::RejectedRequest { message, .. } => exception_with(400, message.clone()),
        ProxyHookError::SensitiveDataRoute(route) => exception_with(500, route.to_string()),
        ProxyHookError::ModifyResponse(modified) => exception_with(500, modified.message.clone()),
        ProxyHookError::Other(message) => exception_with(500, message.clone()),
    }
}

fn exception_with(status: u16, message: String) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
