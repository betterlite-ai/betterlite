use std::panic::Location;

use axum::response::Response;
use betterlite_server_base::error_body::denial_response;
use betterlite_server_management::key_management::error::CaughtFailure;

use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::state::ServerState;

// A plain Python exception, as the route raises one when no HTTP status belongs to it.
#[cfg_attr(test, mutants::skip)]
pub(super) fn plain_exception(message: &str) -> CaughtFailure {
    CaughtFailure::Failure {
        class: "Exception",
        message: message.to_owned(),
    }
}

// CaughtFailure as B2400's projector reads it: an HTTPException's status and text, or the exception itself.
#[cfg_attr(test, mutants::skip)]
pub(super) fn caught(failure: &CaughtFailure) -> CaughtException<'_> {
    match failure {
        CaughtFailure::Http { status, detail } => CaughtException::Http(HttpFailure {
            status_code: *status,
            detail: detail.text().to_owned(),
        }),
        CaughtFailure::Proxy(proxy) => CaughtException::Proxy(proxy.as_ref().clone()),
        CaughtFailure::Failure { class, message } => CaughtException::Failure(FailureFacts {
            message,
            exception_type: class,
            status_code: None,
            param: None,
            database_error: None,
            location: Location::caller(),
        }),
    }
}

// The route's own except at the end of regenerate_key_fn and of reset_key_spend_fn: log under the route's label, then answer with the B2400 projection.
#[cfg_attr(test, mutants::skip)]
pub(super) fn failure_response(
    state: &ServerState,
    label: &str,
    failure: &CaughtFailure,
) -> Response {
    tracing::error!("{label}: {}", failure.message());
    let exception = handle_exception_on_proxy(
        caught(failure),
        None,
        &*state.proxy_diagnostics.notices,
        None,
    );
    denial_response(&exception)
}
