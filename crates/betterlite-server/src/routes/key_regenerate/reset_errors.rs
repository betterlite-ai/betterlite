use axum::response::Response;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_spend::key_spend_reset::error::KeySpendResetError;

use super::errors;
// reset.rs answers its value error through the same detail renderer, so the route keeps that name here.
pub(super) use super::fastapi_envelope::detail;
use super::fastapi_envelope::{render_lookup, validation};
use crate::state::ServerState;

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
        other @ (KeySpendResetError::Database(_)
        | KeySpendResetError::Counter(_)
        | KeySpendResetError::Duration(_)
        | KeySpendResetError::Windows(_)
        | KeySpendResetError::Json(_)
        | KeySpendResetError::SpendOutOfRange(_)
        | KeySpendResetError::WindowOverflow) => unhandled(state, &other),
    }
}

// The final except: the route's log line, then the same B2400 projection the regenerate route answers with.
#[cfg_attr(test, mutants::skip)]
fn unhandled(state: &ServerState, error: &KeySpendResetError) -> Response {
    let failure = CaughtFailure::Failure {
        class: "Exception",
        message: error.to_string(),
    };
    errors::failure_response(state, "Error resetting key spend", &failure)
}
