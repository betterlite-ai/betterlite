use std::collections::BTreeMap;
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
    let message = error.to_string();
    let caught = match error {
        CustomerUpdateError::MissingCustomer { .. } => {
            CaughtException::Proxy(not_found_exception(message, USER_ID))
        }
        CustomerUpdateError::Permission(permission) => match permission.status_code() {
            Some(StatusCode::BAD_REQUEST) => CaughtException::Http(HttpFailure {
                status_code: BAD_REQUEST_STATUS,
                detail: message,
            }),
            Some(_) | None => CaughtException::Failure(internal_facts(&message)),
        },
        CustomerUpdateError::DbNotConnected
        | CustomerUpdateError::EmptyUserId { .. }
        | CustomerUpdateError::MissingUpdateResult { .. }
        | CustomerUpdateError::Store(_)
        | CustomerUpdateError::Cache(_)
        | CustomerUpdateError::Encoding(_) => CaughtException::Failure(internal_facts(&message)),
    };
    let exception = handle_exception_on_proxy(caught, None, state.diagnostics.as_ref(), None);
    denial_response(&exception)
}

// delete_end_user: the same split, with user_ids as the 404 param.
pub(crate) fn delete_error(
    state: &CustomerUpdateRouteState,
    error: &CustomerDeleteError,
) -> Response {
    tracing::error!(
        "litellm.proxy.management_endpoints.customer_endpoints.delete_end_user(): Exception occured - {error}"
    );
    let message = error.to_string();
    let caught = match error {
        CustomerDeleteError::MissingCustomers { .. } => {
            CaughtException::Proxy(not_found_exception(message, USER_IDS))
        }
        CustomerDeleteError::DbNotConnected
        | CustomerDeleteError::EmptyUserIds { .. }
        | CustomerDeleteError::Store(_)
        | CustomerDeleteError::Cache(_)
        | CustomerDeleteError::Format(_)
        | CustomerDeleteError::Count => CaughtException::Failure(internal_facts(&message)),
    };
    let exception = handle_exception_on_proxy(caught, None, state.diagnostics.as_ref(), None);
    denial_response(&exception)
}

// ProxyException(message=..., type="not_found", code=404, param=...) survives handle_exception_on_proxy unchanged.
fn not_found_exception(message: String, param: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: NOT_FOUND.to_owned(),
        param: Some(param.to_owned()),
        code: ExceptionCode::Status(i64::from(NOT_FOUND_STATUS)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// A plain exception becomes the 500 internal_server_error record, with no param.
fn internal_facts(message: &str) -> FailureFacts<'_> {
    FailureFacts {
        message,
        exception_type: EXCEPTION,
        status_code: None,
        param: None,
        database_error: None,
        location: Location::caller(),
    }
}
