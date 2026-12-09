use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_base::error_body::denial_response;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_spend::key_spend_reset::error::KeySpendResetError;
use serde::Serialize;

use super::errors::caught;
use crate::api::proxy_endpoint_support::handle_exception_on_proxy;
use crate::state::ServerState;

// FastAPI's HTTPException(detail=<string>)
#[derive(Serialize)]
struct TextDetail {
    detail: String,
}

// FastAPI's HTTPException(detail={"error": <string>})
#[derive(Serialize)]
struct ObjectDetail {
    detail: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

// FastAPI's request-validation handler sends one issue per failed field, with the body prefix.
#[derive(Serialize)]
struct IssuesDetail {
    detail: Vec<ValidationIssue>,
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: String,
}

// The facts B865's failure span carries: the handler's own HTTPExceptions, then the final except's Exception.
#[cfg_attr(test, mutants::skip)]
pub(super) fn facts(error: &KeySpendResetError) -> ExceptionFacts {
    let class = if error.status().is_some() {
        "HTTPException"
    } else {
        "Exception"
    };
    failure_facts(class, error.to_string(), error.status())
}

// The handler's except HTTPException: raise leaves the detail untouched; its final except hands the rest to B2400.
#[cfg_attr(test, mutants::skip)]
pub(super) fn render(state: &ServerState, error: KeySpendResetError) -> Response {
    match error {
        KeySpendResetError::Team(lookup) => render_lookup(&lookup),
        KeySpendResetError::RequestValidation { message } => validation(&message),
        other @ (KeySpendResetError::NoDatabase
        | KeySpendResetError::KeyNotFound { .. }
        | KeySpendResetError::BadRequest { .. }
        | KeySpendResetError::AccessDenied
        | KeySpendResetError::UpdateFailed) => detail(other.status(), true, other.to_string()),
        other => unhandled(state, &other),
    }
}

// B052 built a management auth whose caller fields do not parse as a TeamCaller; the source reads them as fields.
#[cfg_attr(test, mutants::skip)]
pub(super) fn caller_failure(error: &TeamAccessError) -> Response {
    detail(error.status(), true, error.to_string())
}

// B737 raises its own HTTPException; B757 renders the same status and detail shape.
#[cfg_attr(test, mutants::skip)]
fn render_lookup(error: &TeamLookupError) -> Response {
    match error.http() {
        Some((status, Detail::Error)) => detail(Some(status), true, error.to_string()),
        Some((status, Detail::Text)) => detail(Some(status), false, error.to_string()),
        None => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

// The final except: log, then answer with B2400's internal_server_error projection.
#[cfg_attr(test, mutants::skip)]
fn unhandled(state: &ServerState, error: &KeySpendResetError) -> Response {
    let message = error.to_string();
    tracing::error!("Error resetting key spend: {message}");
    let failure = CaughtFailure::Failure {
        class: "Exception",
        message,
    };
    let exception = handle_exception_on_proxy(
        caught(&failure),
        None,
        &*state.proxy_diagnostics.notices,
        None,
    );
    denial_response(&exception)
}

// FastAPI renders HTTPException(detail=...) as {"detail": <detail unchanged>}; a failure with no HTTP status keeps the gateway's plain 500.
#[cfg_attr(test, mutants::skip)]
fn detail(status_code: Option<u16>, object: bool, message: String) -> Response {
    let Some(carried) = status_code else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let status = StatusCode::from_u16(carried).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if object {
        return (
            status,
            Json(ObjectDetail {
                detail: ErrorDetail { error: message },
            }),
        )
            .into_response();
    }
    (status, Json(TextDetail { detail: message })).into_response()
}

#[cfg_attr(test, mutants::skip)]
fn validation(message: &str) -> Response {
    let issue = if message.contains("missing field") {
        ValidationIssue {
            kind: "missing",
            loc: ["body", "reset_to"],
            msg: "Field required".to_owned(),
        }
    } else if message.contains("not a boolean") {
        ValidationIssue {
            kind: "value_error",
            loc: ["body", "reset_to"],
            msg: format!("Value error, {message}"),
        }
    } else {
        ValidationIssue {
            kind: "float_parsing",
            loc: ["body", "reset_to"],
            msg: "Input should be a valid number".to_owned(),
        }
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(IssuesDetail {
            detail: vec![issue],
        }),
    )
        .into_response()
}
