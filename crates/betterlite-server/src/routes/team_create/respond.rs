use std::panic::Location;

use axum::http::StatusCode;
use axum::response::Response;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_management::team_create::error::{Detail, NO_DATABASE, TeamCreateError};

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::error_body::json_error;
use crate::sso_login_entry::response::proxy_exception;

// The facts the wrapper logs when a live parent span exists; these calls pass none.
pub(super) fn facts(error: &TeamCreateError) -> ExceptionFacts {
    match error {
        TeamCreateError::Http { status, .. } => {
            failure_facts("HTTPException", error.to_string(), Some(*status))
        }
        TeamCreateError::NoDatabase | TeamCreateError::Failure { .. } => {
            failure_facts("InternalServerError", error.to_string(), Some(500))
        }
    }
}

pub(super) fn internal_error() -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal Server Error",
        "internal_server_error",
        "500",
    )
}

// handle_exception_on_proxy keeps an HTTPException's status and renders its detail as the message.
pub(super) fn render(notices: &BugReportNotices, error: &TeamCreateError) -> Response {
    let exception = match error {
        TeamCreateError::Http { status, detail } => CaughtException::Http(HttpFailure {
            status_code: *status,
            detail: detail.to_string(),
        }),
        TeamCreateError::NoDatabase => CaughtException::Http(HttpFailure {
            status_code: 500,
            detail: Detail::error(String::from(NO_DATABASE)).to_string(),
        }),
        TeamCreateError::Failure { message } => CaughtException::Failure(FailureFacts {
            message,
            exception_type: "InternalServerError",
            status_code: None,
            param: None,
            database_error: None,
            location: Location::caller(),
        }),
    };
    let proxy = handle_exception_on_proxy(exception, None, notices, None);
    proxy_exception(&proxy)
}
