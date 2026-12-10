use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_management::team_member_resets::error::ResetError;

use crate::routes::key_regenerate::fastapi_envelope::{detail, render_lookup, validation};

// What a handler can fail with before the route renders it: the reset's own errors and the management default auth, which the wrapper builds before the handler body runs.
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
        other @ (ResetError::NoDatabase
        | ResetError::AccessDenied
        | ResetError::SelfReset
        | ResetError::NotAMember { .. }
        | ResetError::BadRequest { .. }
        | ResetError::SpendResetUnavailable(_)
        | ResetError::Database(_)
        | ResetError::Invalidation(_)) => detail(
            other.status(),
            !matches!(other, ResetError::AccessDenied),
            other.to_string(),
        ),
    }
}
