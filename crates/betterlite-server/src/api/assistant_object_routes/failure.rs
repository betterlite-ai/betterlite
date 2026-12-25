use axum::Json as JsonBody;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_models::decisions::Json;
use serde::Serialize;

// ProxyException.__init__ rewrites these messages to a fixed code (proxy/_types.py#L4354-L4359).
const NO_HEALTHY_DEPLOYMENT: &str = "No healthy deployment available";
const NO_DEPLOYMENTS: &str = "No deployments available";
const TAG_ROUTING_DENIED: &str = "Not allowed to access model due to tags configuration";
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

// The exception a handler caught: an HTTPException this route raised, or one the SDK threw.
pub(crate) enum HandledFailure {
    Http { status: u16, detail: Json },
    Raised(RouteFailure),
}

// The attributes the legacy handler reads off a non-HTTP exception: type, param, code and status_code.
pub(crate) struct RouteFailure {
    pub(crate) status: Option<u16>,
    pub(crate) kind: WireField,
    pub(crate) param: WireField,
    pub(crate) code: WireField,
    pub(crate) message: String,
}

impl RouteFailure {
    // a plain exception carries none of the four attributes
    pub(crate) const fn plain(message: String) -> Self {
        Self {
            status: None,
            kind: WireField::MISSING,
            param: WireField::MISSING,
            code: WireField::MISSING,
            message,
        }
    }
}

impl HandledFailure {
    // Python's str() of the caught exception, which both the hook and the log line print
    pub(crate) fn message(&self) -> String {
        match self {
            // Starlette's HTTPException has no message attribute, so the handler reads str(detail)
            Self::Http { status, detail } => format!("{status}: {}", detail_text(detail)),
            Self::Raised(failure) => failure.message.clone(),
        }
    }
}

// str() of a detail: a string stays itself, every other value prints as its repr
fn detail_text(detail: &Json) -> String {
    match detail {
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            detail_repr(detail)
        }
    }
}

// The except branch's ProxyException(...), then the shared handler's status and body.
pub(crate) fn legacy_response(failure: &HandledFailure, list: bool) -> Response {
    let (status, kind, param, code, message) = attributes(failure);
    // get_assistants passes the status, while the two writes pass the exception's code attribute
    let mut code_text = if list {
        status.unwrap_or(500_u16).to_string()
    } else {
        match code {
            WireField::Missing(_marker) => status.unwrap_or(500_u16).to_string(),
            WireField::Null => String::from("None"),
            WireField::Text(text) => text,
        }
    };
    // ProxyException.__init__ rewrites these three messages to a fixed code
    code_text = if message.contains(NO_HEALTHY_DEPLOYMENT) || message.contains(NO_DEPLOYMENTS) {
        String::from("429")
    } else if message.contains(TAG_ROUTING_DENIED) {
        String::from("401")
    } else {
        code_text
    };
    let parsed = if code_text.is_empty() {
        Some(500_u16)
    } else {
        code_text.trim().parse::<u16>().ok()
    };
    let Some(status_code) = parsed else {
        return internal_server_error();
    };
    let body = ErrorResponse {
        error: ErrorObject {
            message,
            error_type: kind,
            param,
            code: WireField::Text(code_text),
        },
    };
    let wire_status =
        StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (wire_status, JsonBody(body)).into_response()
}

fn attributes(failure: &HandledFailure) -> (Option<u16>, WireField, WireField, WireField, String) {
    match failure {
        // getattr defaults on a Starlette HTTPException: no type, param or code attribute at all
        HandledFailure::Http { status, detail } => (
            Some(*status),
            WireField::MISSING,
            WireField::MISSING,
            WireField::MISSING,
            detail_text(detail),
        ),
        HandledFailure::Raised(raised) => (
            raised.status,
            raised.kind.clone(),
            raised.param.clone(),
            raised.code.clone(),
            raised.message.clone(),
        ),
    }
}

// The second exception in the shared handler: the unhandled-exception handler's envelope, no param or code.
fn internal_server_error() -> Response {
    let body = SanitizedResponse {
        error: SanitizedError {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_TYPE,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, JsonBody(body)).into_response()
}

#[derive(Serialize)]
struct SanitizedResponse {
    error: SanitizedError,
}

#[derive(Serialize)]
struct SanitizedError {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

// The repr text LiteLLM's detail messages carry (proxy_server.py#L13093-L13094)
fn detail_repr(value: &Json) -> String {
    match value {
        Json::Null => String::from("None"),
        Json::Bool(true) => String::from("True"),
        Json::Bool(false) => String::from("False"),
        Json::Number(number) => number.to_string(),
        Json::Text(text) => quoted_text(text),
        Json::List(items) => {
            let rendered: Vec<String> = items.iter().map(detail_repr).collect();
            format!("[{}]", rendered.join(", "))
        }
        Json::Object(fields) => {
            let rendered: Vec<String> = fields
                .iter()
                .map(|(name, item)| format!("{}: {}", quoted_text(name), detail_repr(item)))
                .collect();
            format!("{{{}}}", rendered.join(", "))
        }
    }
}

fn quoted_text(text: &str) -> String {
    let mut rendered = String::with_capacity(text.len().saturating_add(2));
    rendered.push('\'');
    for character in text.chars() {
        match character {
            '\\' => rendered.push_str("\\\\"),
            '\'' => rendered.push_str("\\'"),
            '\n' => rendered.push_str("\\n"),
            '\r' => rendered.push_str("\\r"),
            '\t' => rendered.push_str("\\t"),
            other => rendered.push(other),
        }
    }
    rendered.push('\'');
    rendered
}
