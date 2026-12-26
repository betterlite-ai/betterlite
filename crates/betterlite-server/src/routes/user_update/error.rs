use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_management::user_update::error::UserUpdateError;

const PROXY_EXCEPTION: &str = "ProxyException";

// Every failure user_update raises leaves through its own except, which answers as a ProxyException.
#[cfg_attr(test, mutants::skip)]
pub(super) fn facts(error: &UserUpdateError) -> ExceptionFacts {
    let exception = error.route_exception();
    let status = exception.code.parse::<u16>().ok();
    failure_facts(PROXY_EXCEPTION, exception.message, status)
}
