use std::panic::Location;

use axum::http::StatusCode;
use axum::response::Response;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::customer_read::error::{
    CustomerActivityError, CustomerCaught, CustomerReadError,
};
use betterlite_server_management::organization_activity::DailyActivityFailure;

use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::auth::auth_resource_grants::denial_response;
use crate::error_body::json_error;
use crate::spend::totals::responses::detail_error;

use super::state::CustomerReadState;

const EXCEPTION: &str = "Exception";

// Info and list catch every exception and hand it to B2400's shared mapper, like LiteLLM does.
pub(crate) fn info_list_error(state: &CustomerReadState, error: &CustomerReadError) -> Response {
    let exception = match error.caught() {
        CustomerCaught::Http {
            status_code,
            detail,
        } => handle_exception_on_proxy(
            CaughtException::Http(HttpFailure {
                status_code,
                detail,
            }),
            None,
            state.diagnostics.as_ref(),
            None,
        ),
        CustomerCaught::Proxy(proxy) => handle_exception_on_proxy(
            CaughtException::Proxy(proxy),
            None,
            state.diagnostics.as_ref(),
            None,
        ),
        CustomerCaught::Failure {
            message,
            status_code,
        } => {
            let facts = FailureFacts {
                message: &message,
                exception_type: EXCEPTION,
                status_code,
                param: None,
                database_error: None,
                location: Location::caller(),
            };
            handle_exception_on_proxy(
                CaughtException::Failure(facts),
                None,
                state.diagnostics.as_ref(),
                None,
            )
        }
    };
    denial_response(&exception)
}

// Activity has no local mapping in LiteLLM: raised HTTP errors keep their status and detail.error,
// and a failed read answers the shared 500 without the driver's text.
pub(crate) fn activity_error(error: &CustomerActivityError) -> Response {
    match error {
        CustomerActivityError::AdminOnly { .. } => {
            detail_error(StatusCode::UNAUTHORIZED, &error.to_string())
        }
        CustomerActivityError::DatabaseNotConnected => detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            CommonProxyErrors::DbNotConnectedError.as_str(),
        ),
        CustomerActivityError::Activity(DailyActivityFailure::InvalidDate { reason }) => {
            detail_error(StatusCode::BAD_REQUEST, reason)
        }
        CustomerActivityError::Store(_)
        | CustomerActivityError::Activity(DailyActivityFailure::Failed { .. }) => {
            tracing::warn!(error = %error, "the customer daily activity read failed");
            internal_error()
        }
    }
}

pub(crate) fn internal_error() -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error",
        "internal_server_error",
        "500",
    )
}
