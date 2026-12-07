use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::customer_update::records::{
    DeleteCustomerRequest, UpdateCustomerRequest,
};
use betterlite_server_management::customer_update::service::{delete_customers, update_customer};
use betterlite_server_management::proxy_request_contracts::ContractError;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::organization_create::caller::OrgCaller;

use super::error::{RouteFailure, failure_response, missing_store};
use super::state::{CustomerOperation, CustomerUpdateRouteState};

pub(crate) const CUSTOMER_UPDATE_PATH: &str = "/customer/update";
pub(crate) const END_USER_UPDATE_PATH: &str = "/end_user/update";
pub(crate) const CUSTOMER_DELETE_PATH: &str = "/customer/delete";
pub(crate) const END_USER_DELETE_PATH: &str = "/end_user/delete";

const INVALID_BODY: &str = "JSON decode error";
const VALUE_ERROR: &str = "value_error";
const JSON_INVALID: &str = "json_invalid";

pub(crate) fn mount(state: Arc<CustomerUpdateRouteState>) -> Router {
    Router::new()
        .route(
            CUSTOMER_UPDATE_PATH,
            post(handle).layer(Extension(CustomerOperation::Update)),
        )
        .route(
            END_USER_UPDATE_PATH,
            post(handle).layer(Extension(CustomerOperation::Update)),
        )
        .route(
            CUSTOMER_DELETE_PATH,
            post(handle).layer(Extension(CustomerOperation::Delete)),
        )
        .route(
            END_USER_DELETE_PATH,
            post(handle).layer(Extension(CustomerOperation::Delete)),
        )
        .with_state(state)
}

// One body for both endpoints: the per-route extension picks the request model, service and error type.
async fn handle(
    State(state): State<Arc<CustomerUpdateRouteState>>,
    Extension(operation): Extension<CustomerOperation>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    match operation {
        CustomerOperation::Update => {
            let request = match decode_contract(&body, UpdateCustomerRequest::from_value) {
                Ok(request) => request,
                Err(response) => return *response,
            };
            let Some(store) = state.store.as_deref() else {
                return failure_response(&state, operation, &missing_store(operation));
            };
            let actor = caller_user_id(&context);
            match update_customer(&request, store, state.cache.as_ref(), actor.as_deref()).await {
                Ok(response) => Json(response).into_response(),
                Err(error) => failure_response(&state, operation, &RouteFailure::from(&error)),
            }
        }
        CustomerOperation::Delete => {
            let request = match decode_delete(&body) {
                Ok(request) => request,
                Err(response) => return *response,
            };
            let Some(store) = state.store.as_deref() else {
                return failure_response(&state, operation, &missing_store(operation));
            };
            match delete_customers(&request, store, state.cache.as_ref()).await {
                Ok(response) => Json(response).into_response(),
                Err(error) => failure_response(&state, operation, &RouteFailure::from(&error)),
            }
        }
    }
}

// Only the update path reads the caller id: the principal already decoded, so a failed reserialize just leaves it null.
fn caller_user_id(context: &AuthContext) -> Option<String> {
    let Ok(org_caller) = OrgCaller::from_principal(&context.principal) else {
        return None;
    };
    org_caller.user_id
}

fn decode_contract<T>(
    body: &[u8],
    parse: fn(&JsonValue) -> Result<T, ContractError>,
) -> Result<T, Box<Response>> {
    let value = decode_json(body)?;
    parse(&value).map_err(|error| {
        Box::new(validation_error(
            VALUE_ERROR,
            &format!("Value error, {}", contract_message(error)),
        ))
    })
}

// TryFrom's impl lifetime is early-bound, so delete gets its own decode instead of a fn pointer.
fn decode_delete(body: &[u8]) -> Result<DeleteCustomerRequest, Box<Response>> {
    let value = decode_json(body)?;
    DeleteCustomerRequest::try_from(&value).map_err(|error| {
        Box::new(validation_error(
            VALUE_ERROR,
            &format!("Value error, {}", contract_message(error)),
        ))
    })
}

// FastAPI answers a body that is not JSON with the json_invalid issue before any model sees it.
fn decode_json(body: &[u8]) -> Result<JsonValue, Box<Response>> {
    serde_json::from_slice(body)
        .map_err(|_error| Box::new(validation_error(JSON_INVALID, INVALID_BODY)))
}

#[derive(Serialize)]
struct ValidationBody<'message> {
    detail: [ValidationIssue<'message>; 1],
}

#[derive(Serialize)]
struct ValidationIssue<'message> {
    #[serde(rename = "type")]
    issue_type: &'static str,
    loc: [&'static str; 1],
    msg: &'message str,
}

// FastAPI's RequestValidationError body: one issue under the body location.
fn validation_error(kind: &'static str, message: &str) -> Response {
    let issue = ValidationIssue {
        issue_type: kind,
        loc: ["body"],
        msg: message,
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail: [issue] }),
    )
        .into_response()
}

fn contract_message(error: ContractError) -> String {
    match error {
        ContractError::Validation { message } => message,
        ContractError::Decode { source } => source.to_string(),
    }
}
