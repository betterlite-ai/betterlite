use std::collections::BTreeMap;
use std::error::Error;
use std::panic::Location;

use axum::http::StatusCode;
use axum::response::Response;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_management::customer_update::error::{
    CustomerDeleteError, CustomerUpdateError,
};

use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::auth::auth_resource_grants::denial_response;

use super::state::CustomerUpdateRouteState;

const NOT_FOUND: &str = "not_found";
const EXCEPTION: &str = "Exception";
const NOT_FOUND_STATUS: u16 = 404;
const BAD_REQUEST_STATUS: u16 = 400;
const USER_ID: &str = "user_id";
const USER_IDS: &str = "user_ids";

// update_end_user: a ProxyException 404 keeps its param, an HTTPException 400 keeps its status, everything else is a 500.
pub(crate) fn update_error(
    state: &CustomerUpdateRouteState,
    error: &CustomerUpdateError,
) -> Response {
    tracing::error!(
        "litellm.proxy.management_endpoints.customer_endpoints.update_end_user(): Exception occured - {error}"
    );
    match error {
        CustomerUpdateError::MissingCustomer { .. } => {
            proxy_not_found(state, error.to_string(), USER_ID)
        }
        CustomerUpdateError::Permission(permission) => match permission.status_code() {
            Some(StatusCode::BAD_REQUEST) => {
                proxy_http(state, BAD_REQUEST_STATUS, &error.to_string())
            }
            Some(_) | None => proxy_failure(state, error),
        },
        CustomerUpdateError::DbNotConnected
        | CustomerUpdateError::EmptyUserId { .. }
        | CustomerUpdateError::MissingUpdateResult { .. }
        | CustomerUpdateError::Store(_)
        | CustomerUpdateError::Cache(_)
        | CustomerUpdateError::Encoding(_) => proxy_failure(state, error),
    }
}

// delete_end_user: the same split, with user_ids as the 404 param.
pub(crate) fn delete_error(
    state: &CustomerUpdateRouteState,
    error: &CustomerDeleteError,
) -> Response {
    tracing::error!(
        "litellm.proxy.management_endpoints.customer_endpoints.delete_end_user(): Exception occured - {error}"
    );
    match error {
        CustomerDeleteError::MissingCustomers { .. } => {
            proxy_not_found(state, error.to_string(), USER_IDS)
        }
        CustomerDeleteError::DbNotConnected
        | CustomerDeleteError::EmptyUserIds { .. }
        | CustomerDeleteError::Store(_)
        | CustomerDeleteError::Cache(_)
        | CustomerDeleteError::Format(_)
        | CustomerDeleteError::Count => proxy_failure(state, error),
    }
}

// ProxyException(message=..., type="not_found", code=404, param=...) survives handle_exception_on_proxy unchanged.
fn proxy_not_found(state: &CustomerUpdateRouteState, message: String, param: &str) -> Response {
    let exception = ProxyException::new(ProxyExceptionInit {
        message,
        error_type: NOT_FOUND.to_owned(),
        param: Some(param.to_owned()),
        code: ExceptionCode::Status(i64::from(NOT_FOUND_STATUS)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let mapped = handle_exception_on_proxy(
        CaughtException::Proxy(exception),
        None,
        state.diagnostics.as_ref(),
        None,
    );
    denial_response(&mapped)
}

// handle_exception_on_proxy builds the ProxyException; the route answers it with LiteLLM's error envelope.
pub(crate) fn proxy_failure(state: &CustomerUpdateRouteState, error: &dyn Error) -> Response {
    let message = error.to_string();
    let facts = FailureFacts {
        message: &message,
        exception_type: EXCEPTION,
        status_code: None,
        param: None,
        database_error: None,
        location: Location::caller(),
    };
    let exception = handle_exception_on_proxy(
        CaughtException::Failure(facts),
        None,
        state.diagnostics.as_ref(),
        None,
    );
    denial_response(&exception)
}

// An HTTPException keeps its status and its detail, but the mapper types every one of them internal_server_error.
fn proxy_http(state: &CustomerUpdateRouteState, status: u16, message: &str) -> Response {
    let facts = HttpFailure {
        status_code: status,
        detail: message.to_owned(),
    };
    let exception = handle_exception_on_proxy(
        CaughtException::Http(facts),
        None,
        state.diagnostics.as_ref(),
        None,
    );
    denial_response(&exception)
}
