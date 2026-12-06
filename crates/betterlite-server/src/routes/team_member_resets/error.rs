use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_management::team_member_resets::error::ResetError;

use crate::error_handlers::request::failure_facts;

// What a handler can fail with before the route renders it: the reset's own errors and the
// management default auth, which the wrapper builds before the handler body runs.
#[derive(Debug, thiserror::Error)]
pub(super) enum ResetRouteError {
    #[error(transparent)]
    Reset(#[from] ResetError),
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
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
        other => detail(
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

// FastAPI's handlers render HTTPException(detail=...) as {"detail": <detail unchanged>};
// a dependency failure with no HTTP status keeps the gateway's plain 500.
#[cfg_attr(test, mutants::skip)]
fn detail(status: Option<u16>, object: bool, message: String) -> Response {
    let Some(status) = status else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let detail = if object {
        serde_json::json!({ "error": message })
    } else {
        serde_json::json!(message)
    };
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(serde_json::json!({ "detail": detail })),
    )
        .into_response()
}

// FastAPI's request-validation handler sends one issue per failed field, with the body prefix.
#[cfg_attr(test, mutants::skip)]
fn validation(message: &str) -> Response {
    let issue = if message.contains("missing field") {
        serde_json::json!({"type": "missing", "loc": ["body", "reset_to"], "msg": "Field required"})
    } else if message.contains("not a boolean") {
        serde_json::json!({
            "type": "value_error",
            "loc": ["body", "reset_to"],
            "msg": format!("Value error, {message}"),
        })
    } else {
        serde_json::json!({
            "type": "float_parsing",
            "loc": ["body", "reset_to"],
            "msg": "Input should be a valid number",
        })
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({ "detail": [issue] })),
    )
        .into_response()
}
