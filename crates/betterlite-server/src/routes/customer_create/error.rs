use std::collections::BTreeMap;
use std::error::Error;
use std::panic::Location;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_management::customer_create::error::{BlockError, CustomerCreateError};
use serde::Serialize;

use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::auth::auth_resource_grants::denial_response;

use super::state::CustomerRouteState;

pub(crate) const INVALID_BODY: &str = "JSON decode error";
const BAD_REQUEST: &str = "bad_request";
const USER_ID: &str = "user_id";
const EXCEPTION: &str = "Exception";
const UNPROCESSABLE: u16 = 422;
const BAD_REQUEST_STATUS: u16 = 400;

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

#[derive(Serialize)]
struct DetailBody {
    detail: ErrorDetail,
}

#[derive(Serialize)]
pub(crate) struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<&'static str>,
    msg: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

pub(crate) fn detail_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(DetailBody {
            detail: ErrorDetail {
                error: message.to_owned(),
            },
        }),
    )
        .into_response()
}

pub(crate) fn validation_error(kind: &'static str, message: String) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody {
            detail: vec![ValidationIssue {
                kind,
                loc: vec!["body"],
                msg: message,
            }],
        }),
    )
        .into_response()
}

// FastAPI's validation handler answers type, loc and msg; the pydantic message follows "Value error, ".
pub(crate) fn contract_error(message: String) -> Response {
    validation_error("value_error", format!("Value error, {message}"))
}

// The block endpoint catches every failure into HTTPException 500 detail.error=str(e).
pub(crate) fn block_error(error: &BlockError) -> Response {
    detail_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string())
}

// new_end_user: HTTPExceptions keep their status, everything else is the 500 internal-server-error shape.
pub(crate) fn create_error(state: &CustomerRouteState, error: &CustomerCreateError) -> Response {
    match error {
        CustomerCreateError::Duplicate { user_id } => duplicate(user_id),
        CustomerCreateError::NoRouter => proxy_http(
            state,
            UNPROCESSABLE,
            CommonProxyErrors::NoLlmRouter.as_str(),
        ),
        CustomerCreateError::UnknownDefaultModel { .. } => {
            proxy_http(state, UNPROCESSABLE, &error.to_string())
        }
        CustomerCreateError::Guard(ManagementGuardError::BudgetDuration { message, status }) => {
            proxy_http(state, status.as_u16(), message)
        }
        CustomerCreateError::Guard(_) => proxy_failure(state, error, None),
        CustomerCreateError::BudgetCreate(store) => {
            proxy_http(state, UNPROCESSABLE, &store.to_string())
        }
        CustomerCreateError::Permission(permission) => match permission.status_code() {
            Some(StatusCode::BAD_REQUEST) => {
                proxy_http(state, BAD_REQUEST_STATUS, &error.to_string())
            }
            Some(_) | None => proxy_failure(state, error, None),
        },
        CustomerCreateError::Store(store) => proxy_failure(state, error, store.database_error()),
        CustomerCreateError::Cache(_)
        | CustomerCreateError::Duration(_)
        | CustomerCreateError::ResetOffset
        | CustomerCreateError::Encoding(_) => proxy_failure(state, error, None),
    }
}

// handle_exception_on_proxy builds the ProxyException; the route answers it with LiteLLM's error envelope.
pub(crate) fn proxy_failure(
    state: &CustomerRouteState,
    error: &dyn Error,
    database_error: Option<&DbError>,
) -> Response {
    let message = error.to_string();
    let facts = FailureFacts {
        message: &message,
        exception_type: EXCEPTION,
        status_code: None,
        param: None,
        database_error,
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

fn proxy_http(state: &CustomerRouteState, status: u16, message: &str) -> Response {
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

// ProxyException(message=..., type="bad_request", code=400, param="user_id"), raised for the uniqueness text.
fn duplicate(user_id: &str) -> Response {
    let exception = ProxyException::new(ProxyExceptionInit {
        message: format!(
            "Customer already exists, passed user_id={user_id}. Please pass a new user_id."
        ),
        error_type: BAD_REQUEST.to_owned(),
        param: Some(USER_ID.to_owned()),
        code: ExceptionCode::Status(i64::from(BAD_REQUEST_STATUS)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    denial_response(&exception)
}
