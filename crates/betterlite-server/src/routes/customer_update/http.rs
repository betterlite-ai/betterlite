use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::customer_update::error::{
    CustomerDeleteError, CustomerUpdateError,
};
use betterlite_server_management::customer_update::records::{
    DeleteCustomerRequest, UpdateCustomerRequest,
};
use betterlite_server_management::customer_update::service::{delete_customers, update_customer};
use betterlite_server_management::proxy_request_contracts::ContractError;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::organization_create::caller::OrgCaller;

use super::error::{delete_error, update_error};
use super::state::CustomerUpdateRouteState;

pub(crate) const CUSTOMER_UPDATE_PATH: &str = "/customer/update";
pub(crate) const END_USER_UPDATE_PATH: &str = "/end_user/update";
pub(crate) const CUSTOMER_DELETE_PATH: &str = "/customer/delete";
pub(crate) const END_USER_DELETE_PATH: &str = "/end_user/delete";

const INVALID_BODY: &str = "JSON decode error";
const VALUE_ERROR: &str = "value_error";
const JSON_INVALID: &str = "json_invalid";

pub(crate) fn mount(state: Arc<CustomerUpdateRouteState>) -> Router {
    Router::new()
        .route(CUSTOMER_UPDATE_PATH, post(update))
        .route(END_USER_UPDATE_PATH, post(update))
        .route(CUSTOMER_DELETE_PATH, post(delete))
        .route(END_USER_DELETE_PATH, post(delete))
        .with_state(state)
}

async fn update(
    State(state): State<Arc<CustomerUpdateRouteState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let request = match decode_contract(&body, UpdateCustomerRequest::from_value) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let Some(store) = state.store.as_deref() else {
        return update_error(&state, &CustomerUpdateError::DbNotConnected);
    };
    // the principal already decoded; only its key record could fail to reserialize, and then there is no caller id
    let caller_id = OrgCaller::from_principal(&context.principal)
        .ok()
        .and_then(|org_caller| org_caller.user_id);
    match update_customer(&request, store, state.cache.as_ref(), caller_id.as_deref()).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => update_error(&state, &error),
    }
}

async fn delete(
    State(state): State<Arc<CustomerUpdateRouteState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(_context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let request = match decode_contract(&body, DeleteCustomerRequest::from_value) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let Some(store) = state.store.as_deref() else {
        return delete_error(&state, &CustomerDeleteError::DbNotConnected);
    };
    match delete_customers(&request, store, state.cache.as_ref()).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => delete_error(&state, &error),
    }
}

fn decode_contract<T>(
    body: &[u8],
    parse: fn(&JsonValue) -> Result<T, ContractError>,
) -> Result<T, Box<Response>> {
    let value = decode_json(body)?;
    parse(&value).map_err(|error| {
        Box::new(validation_error(
            VALUE_ERROR,
            format!("Value error, {}", contract_message(error)),
        ))
    })
}

// FastAPI answers a body that is not JSON with the json_invalid issue before any model sees it.
fn decode_json(body: &[u8]) -> Result<JsonValue, Box<Response>> {
    serde_json::from_slice(body)
        .map_err(|_error| Box::new(validation_error(JSON_INVALID, INVALID_BODY.to_owned())))
}

// FastAPI's RequestValidationError body: one issue under the body location.
fn validation_error(kind: &'static str, message: String) -> Response {
    let body = serde_json::json!({
        "detail": [{"type": kind, "loc": ["body"], "msg": message}],
    });
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

fn contract_message(error: ContractError) -> String {
    match error {
        ContractError::Validation { message } => message,
        ContractError::Decode { source } => source.to_string(),
    }
}
