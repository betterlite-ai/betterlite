use axum::response::Response;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_management::user_update::error::UserUpdateError;

use crate::error_body::denial_response;

const PROXY_EXCEPTION: &str = "ProxyException";

// Every failure user_update raises leaves through its own except, which answers as a ProxyException.
#[cfg_attr(test, mutants::skip)]
pub(super) fn facts(error: &UserUpdateError) -> ExceptionFacts {
    let exception = error.route_exception();
    let status = exception.code.parse::<u16>().ok();
    failure_facts(PROXY_EXCEPTION, exception.message, status)
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn failure(error: &UserUpdateError) -> Response {
    denial_response(&error.route_exception())
}
