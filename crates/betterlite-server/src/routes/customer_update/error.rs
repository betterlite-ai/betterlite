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

use super::state::{CustomerOperation, CustomerUpdateRouteState};

const NOT_FOUND: &str = "not_found";
const EXCEPTION: &str = "Exception";
const NOT_FOUND_STATUS: u16 = 404;
const BAD_REQUEST_STATUS: u16 = 400;
const USER_ID: &str = "user_id";
const USER_IDS: &str = "user_ids";

// The three answers the two endpoints share, each keeping the detail text LiteLLM's exception carries.
pub(crate) enum RouteFailure {
    NotFound {
        message: String,
        param: &'static str,
    },
    BadRequest {
        message: String,
    },
    Internal {
        message: String,
    },
}

impl RouteFailure {
    fn message(&self) -> &str {
        match self {
            RouteFailure::NotFound { message, .. }
            | RouteFailure::BadRequest { message }
            | RouteFailure::Internal { message } => message,
        }
    }
}

// update_end_user: a ProxyException 404 keeps its param, an HTTPException 400 keeps its status, everything else is a 500.
impl From<&CustomerUpdateError> for RouteFailure {
    fn from(error: &CustomerUpdateError) -> Self {
        let message = error.to_string();
        match error {
            CustomerUpdateError::MissingCustomer { .. } => RouteFailure::NotFound {
                message,
                param: USER_ID,
            },
            CustomerUpdateError::Permission(permission) => match permission.status_code() {
                Some(StatusCode::BAD_REQUEST) => RouteFailure::BadRequest { message },
                Some(_) | None => RouteFailure::Internal { message },
            },
            CustomerUpdateError::DbNotConnected
            | CustomerUpdateError::EmptyUserId { .. }
            | CustomerUpdateError::MissingUpdateResult { .. }
            | CustomerUpdateError::Store(_)
            | CustomerUpdateError::Cache(_)
            | CustomerUpdateError::Encoding(_) => RouteFailure::Internal { message },
        }
    }
}

// delete_end_user: the same split, with user_ids as the 404 param.
impl From<&CustomerDeleteError> for RouteFailure {
    fn from(error: &CustomerDeleteError) -> Self {
        let message = error.to_string();
        if matches!(error, CustomerDeleteError::MissingCustomers { .. }) {
            return RouteFailure::NotFound {
                message,
                param: USER_IDS,
            };
        }
        RouteFailure::Internal { message }
    }
}

// The no-DB answer differs only in the endpoint's error type, which carries the LiteLLM detail text.
pub(crate) fn missing_store(operation: CustomerOperation) -> RouteFailure {
    match operation {
        CustomerOperation::Update => RouteFailure::from(&CustomerUpdateError::DbNotConnected),
        CustomerOperation::Delete => RouteFailure::from(&CustomerDeleteError::DbNotConnected),
    }
}

// Both except blocks log a line tagged with their own endpoint name before the shared mapper runs.
pub(crate) fn failure_response(
    state: &CustomerUpdateRouteState,
    operation: CustomerOperation,
    failure: RouteFailure,
) -> Response {
    let function = match operation {
        CustomerOperation::Update => "update_end_user",
        CustomerOperation::Delete => "delete_end_user",
    };
    let detail = failure.message().to_owned();
    tracing::error!(
        "litellm.proxy.management_endpoints.customer_endpoints.{function}(): Exception occured - {detail}"
    );
    let exception = match failure {
        RouteFailure::NotFound { message, param } => handle_exception_on_proxy(
            CaughtException::Proxy(not_found_exception(message, param)),
            None,
            state.diagnostics.as_ref(),
            None,
        ),
        RouteFailure::BadRequest { message } => handle_exception_on_proxy(
            CaughtException::Http(HttpFailure {
                status_code: BAD_REQUEST_STATUS,
                detail: message,
            }),
            None,
            state.diagnostics.as_ref(),
            None,
        ),
        RouteFailure::Internal { message } => handle_exception_on_proxy(
            CaughtException::Failure(internal_facts(&message)),
            None,
            state.diagnostics.as_ref(),
            None,
        ),
    };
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
