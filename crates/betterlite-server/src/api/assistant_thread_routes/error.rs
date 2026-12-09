use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::assistant_messages::error::MessageFailure;
use betterlite_core::api::assistant_threads::error::ThreadFailure;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use serde::Serialize;

use crate::api::assistant_dispatch::error::AssistantDispatchError;

use super::ports::{HttpFailure, PrepareFailure};

// LiteLLM's legacy handler reads these attributes off the exception it caught; an absent one renders "None".
#[derive(Debug, Clone)]
pub(crate) struct CallFailure {
    pub(crate) message: String,
    pub(crate) kind: WireField,
    pub(crate) param: WireField,
    pub(crate) code: WireField,
    pub(crate) status: Option<u16>,
}

impl CallFailure {
    // a bare exception: no status_code, type, param or code attribute, so the code falls back to 500
    pub(crate) fn plain(message: String) -> Self {
        Self {
            message,
            kind: WireField::MISSING,
            param: WireField::MISSING,
            code: WireField::MISSING,
            status: None,
        }
    }

    // an HTTPException: it carries a status_code and no type or param attribute
    pub(crate) fn http(failure: HttpFailure) -> Self {
        Self {
            message: failure.message,
            kind: WireField::MISSING,
            param: WireField::MISSING,
            code: WireField::Text(failure.status.to_string()),
            status: Some(failure.status),
        }
    }

    // the class of an SDK error names its litellm type and carries the body's type, param and code
    fn from_class(class: &ErrorClass, message: String) -> Self {
        if matches!(class, ErrorClass::Unclassified(_)) {
            return Self::plain(class_message(class));
        }
        let metadata = class.metadata();
        Self {
            message: format!("litellm.{}: {message}", class_name(class)),
            kind: metadata.error_type,
            param: metadata.param,
            code: metadata
                .openai_code
                .map_or(WireField::Null, WireField::Text),
            status: class_status(class),
        }
    }
}

impl From<&ThreadFailure> for CallFailure {
    fn from(failure: &ThreadFailure) -> Self {
        Self::from_class(&failure.class, class_message(&failure.class))
    }
}

impl From<&MessageFailure> for CallFailure {
    fn from(failure: &MessageFailure) -> Self {
        Self::from_class(&failure.class, class_message(&failure.class))
    }
}

impl From<&AssistantDispatchError> for CallFailure {
    fn from(error: &AssistantDispatchError) -> Self {
        match error {
            AssistantDispatchError::Exception { message }
            | AssistantDispatchError::TypeError { message }
            | AssistantDispatchError::Invalid { message } => Self::plain(message.clone()),
            // str(KeyError) renders the quoted key, which is what the wrapper's f"{e}" catches
            AssistantDispatchError::KeyError { .. } => Self::plain(error.to_string()),
            AssistantDispatchError::Definitions(_)
            | AssistantDispatchError::ReadDelete(_)
            | AssistantDispatchError::Run(_) => Self::plain(error.to_string()),
            AssistantDispatchError::Failure { failure } => Self {
                message: failure.message.clone(),
                kind: failure.kind.clone(),
                param: failure.param.clone(),
                code: failure.code.clone(),
                status: failure.status,
            },
            AssistantDispatchError::Thread { failure } => Self::from(failure.as_ref()),
            AssistantDispatchError::Message(failure) => Self::from(failure.as_ref()),
        }
    }
}

// proxy_server.py#L1888-L1920: the ProxyException handler decides the status from the stored code again.
pub(crate) fn render(failure: &CallFailure) -> Response {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: failure.message.clone(),
        error_type: String::new(),
        param: None,
        code: exception_code(&failure.code, failure.status),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let code_text = exception.code;
    let status = if code_text.is_empty() {
        // int() is skipped for an empty code, so the handler answers 500 with the full body
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        match code_text.parse::<u16>() {
            Ok(value) if (100..=999).contains(&value) => match StatusCode::from_u16(value) {
                Ok(status) => status,
                Err(_) => return internal_error(),
            },
            Ok(_) | Err(_) => return internal_error(),
        }
    };
    let body = ErrorResponse {
        error: ErrorObject {
            message: failure.message.clone(),
            error_type: failure.kind.clone(),
            param: failure.param.clone(),
            code: WireField::Text(code_text),
        },
    };
    (status, Json(body)).into_response()
}

pub(crate) fn render_http(failure: &HttpFailure) -> Response {
    render(&CallFailure::http(HttpFailure {
        status: failure.status,
        message: failure.message.clone(),
    }))
}

// B1103's typed preparation failure: the status it names, its error type and its message.
pub(crate) fn render_prepare(failure: &PrepareFailure) -> Response {
    let status = u16::try_from(failure.status)
        .ok()
        .and_then(|value| StatusCode::from_u16(value).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorResponse {
        error: ErrorObject {
            message: failure.message.clone(),
            error_type: WireField::Text(failure.error_type.clone()),
            param: failure
                .param
                .clone()
                .map_or(WireField::Null, WireField::Text),
            code: WireField::Text(failure.status.to_string()),
        },
    };
    (status, Json(body)).into_response()
}

// the JSON body limit B2489 adds to the decoder: the fields its own rejection names
pub(crate) fn render_limit(error: ApiLimitError) -> Response {
    let fields = error.fields();
    let body = ErrorResponse {
        error: ErrorObject {
            message: error.to_string(),
            error_type: WireField::Text(fields.error_type.to_owned()),
            param: WireField::Text(fields.param.to_owned()),
            code: WireField::Text(fields.code.to_owned()),
        },
    };
    let status = StatusCode::from_u16(fields.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

fn exception_code(code: &WireField, status: Option<u16>) -> ExceptionCode {
    match code {
        WireField::Missing(_) => ExceptionCode::Status(i64::from(status.unwrap_or(500))),
        WireField::Null => ExceptionCode::Absent,
        WireField::Text(text) => ExceptionCode::Text(text.clone()),
    }
}

#[derive(Serialize)]
struct InternalErrorBody {
    error: InternalError,
}

#[derive(Serialize)]
struct InternalError {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

// otel_unhandled_exception_handler's answer once the ProxyException handler itself raised
fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalErrorBody {
            error: InternalError {
                message: "Internal server error",
                error_type: "internal_server_error",
            },
        }),
    )
        .into_response()
}
