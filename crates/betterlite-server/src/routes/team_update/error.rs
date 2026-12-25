use std::collections::BTreeMap;

use axum::response::Response;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_management::team_update::error::TeamUpdateError;

use crate::error_body::denial_response;

const INTERNAL_SERVER_ERROR: &str = "internal_server_error";
const PROXY_EXCEPTION: &str = "ProxyException";

// Every failure update_team raises leaves through handle_exception_on_proxy, which answers as a ProxyException.
#[cfg_attr(test, mutants::skip)]
pub(super) fn facts(error: &TeamUpdateError) -> ExceptionFacts {
    failure_facts(
        PROXY_EXCEPTION,
        error.message().to_owned(),
        Some(error.status_code()),
    )
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn failure(error: &TeamUpdateError) -> Response {
    match error {
        TeamUpdateError::Proxy(exception) => denial_response(exception),
        TeamUpdateError::Http { status, message } => envelope(*status, message),
        TeamUpdateError::Plain { message } => envelope(500, message),
    }
}

// ProxyException(message=str(detail), type=internal_server_error, param=None, code=str(status)).
#[cfg_attr(test, mutants::skip)]
fn envelope(status: u16, message: &str) -> Response {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: INTERNAL_SERVER_ERROR.to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    denial_response(&exception)
}
