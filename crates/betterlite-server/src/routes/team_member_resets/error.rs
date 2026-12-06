use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_management::team_member_resets::error::ResetError;
use serde::Serialize;

use crate::error_handlers::request::failure_facts;

// What a handler can fail with before the route renders it: the reset's own errors and the management default auth, which the wrapper builds before the handler body runs.
#[derive(Debug, thiserror::Error)]
pub(super) enum ResetRouteError {
    #[error(transparent)]
    Reset(#[from] ResetError),
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
}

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

// The facts the management wrapper's failure span carries; the reset raises HTTPException.
#[cfg_attr(test, mutants::skip)]
pub(super) fn facts(error: &ResetError) -> ExceptionFacts {
    let class = if error.status().is_some() {
        "HTTPException"
    } else {
        "Exception"
    };
    failure_facts(class, error.to_string(), error.status())
}

#[cfg_attr(test, mutants::skip)]
impl IntoResponse for ResetRouteError {
    fn into_response(self) -> Response {
        match self {
            Self::DefaultAuth(_error) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
            }
            Self::Reset(error) => render(error),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn render(error: ResetError) -> Response {
    match error {
        ResetError::TeamLookup(lookup) => render_lookup(&lookup),
        ResetError::Access(access) => detail(access.status(), true, access.to_string()),
        ResetError::RequestValidation { message } => validation(&message),
        other @ ResetError::NoDatabase
        | other @ ResetError::AccessDenied
        | other @ ResetError::SelfReset
        | other @ ResetError::NotAMember { .. }
        | other @ ResetError::BadRequest { .. }
        | other @ ResetError::SpendResetUnavailable(_)
        | other @ ResetError::Database(_)
        | other @ ResetError::Invalidation(_) => detail(
            other.status(),
            !matches!(other, ResetError::AccessDenied),
            other.to_string(),
        ),
    }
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

// FastAPI's handlers render HTTPException(detail=...) as {"detail": <detail unchanged>}; a dependency failure with no HTTP status keeps the gateway's plain 500.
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
