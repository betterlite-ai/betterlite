use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::customer_create::budget::BudgetContext;
use betterlite_server_management::customer_create::rows::BlockUsersResponse;
use betterlite_server_management::customer_create::service::{
    CreateContext, RouterModels, block_customers, create_customer, unblock_error_message,
};
use betterlite_server_management::proxy_request_contracts::ContractError;
use betterlite_server_management::proxy_request_contracts::customer::NewCustomerRequest;
use chrono::Utc;
use serde::Deserialize;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::organization_create::caller::OrgCaller;

use super::error::{INVALID_BODY, create_error, detail_error, validation_error};
use super::state::CustomerRouteState;

pub(crate) const CUSTOMER_NEW_PATH: &str = "/customer/new";
pub(crate) const END_USER_NEW_PATH: &str = "/end_user/new";
pub(crate) const CUSTOMER_BLOCK_PATH: &str = "/customer/block";
pub(crate) const END_USER_BLOCK_PATH: &str = "/end_user/block";
pub(crate) const CUSTOMER_UNBLOCK_PATH: &str = "/customer/unblock";
pub(crate) const END_USER_UNBLOCK_PATH: &str = "/end_user/unblock";

// block_user's own detail text: the Prisma client is missing, not the proxy's general database diagnostic
const BLOCK_DB_ERROR: &str = "Postgres DB Not connected";

#[derive(Debug, Deserialize)]
struct BlockUsersRequest {
    user_ids: Vec<String>,
}

pub(crate) fn mount(state: Arc<CustomerRouteState>) -> Router {
    Router::new()
        .route(CUSTOMER_NEW_PATH, post(create))
        .route(END_USER_NEW_PATH, post(create))
        .route(CUSTOMER_BLOCK_PATH, post(block))
        .route(END_USER_BLOCK_PATH, post(block))
        .route(CUSTOMER_UNBLOCK_PATH, post(unblock))
        .route(END_USER_UNBLOCK_PATH, post(unblock))
        .with_state(state)
}

async fn create(
    State(state): State<Arc<CustomerRouteState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let request = match decode_customer(&body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let Some(store) = state.store.as_deref() else {
        return detail_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            CommonProxyErrors::DbNotConnectedError.as_str(),
        );
    };
    // the principal already decoded; only its key record could fail to reserialize, and then there is no caller id
    let caller_id = OrgCaller::from_principal(&context.principal)
        .ok()
        .and_then(|org_caller| org_caller.user_id);
    let budget = BudgetContext {
        settings: &state.budget_reset,
        timezone: &state.timezone,
        now: Utc::now(),
    };
    let create_context = CreateContext {
        caller_id: caller_id.as_deref(),
        router: RouterModels {
            configured: state.router_configured,
            names: &state.model_names,
        },
        budget,
    };
    match create_customer(&request, store, state.cache.as_ref(), &create_context).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => create_error(&state, &error),
    }
}

// Both write handlers reject a missing caller and parse the block body before they do anything else.
fn caller_block_body(
    caller: Option<Extension<AuthContext>>,
    body: &[u8],
) -> Result<BlockUsersRequest, Box<Response>> {
    let Some(Extension(_context)) = caller else {
        return Err(Box::new(authentication_error(
            &AuthenticationFailure::Missing,
        )));
    };
    decode_block(body)
}

async fn block(
    State(state): State<Arc<CustomerRouteState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let request = match caller_block_body(caller, &body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let Some(store) = state.store.as_deref() else {
        return detail_error(StatusCode::INTERNAL_SERVER_ERROR, BLOCK_DB_ERROR);
    };
    match block_customers(&request.user_ids, store, state.cache.as_ref()).await {
        Ok(blocked_users) => Json(BlockUsersResponse { blocked_users }).into_response(),
        Err(error) => detail_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

async fn unblock(
    State(_state): State<Arc<CustomerRouteState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    // FastAPI parses the body before the handler runs, so a malformed one is a 422 even though nothing reads it
    if let Err(response) = caller_block_body(caller, &body) {
        return *response;
    }
    detail_error(StatusCode::BAD_REQUEST, &unblock_error_message())
}

fn decode_customer(body: &[u8]) -> Result<NewCustomerRequest, Box<Response>> {
    let value = decode_json(body)?;
    NewCustomerRequest::from_value(&value).map_err(|error| {
        Box::new(validation_error(
            "value_error",
            format!("Value error, {}", contract_message(error)),
        ))
    })
}

fn decode_block(body: &[u8]) -> Result<BlockUsersRequest, Box<Response>> {
    let value = decode_json(body)?;
    match serde_json::from_value::<BlockUsersRequest>(value) {
        Ok(request) => Ok(request),
        Err(error) => Err(Box::new(validation_error(
            "value_error",
            format!("Value error, {error}"),
        ))),
    }
}

// FastAPI answers a body that is not JSON with the json_invalid issue before any model sees it.
fn decode_json(body: &[u8]) -> Result<JsonValue, Box<Response>> {
    serde_json::from_slice(body)
        .map_err(|_error| Box::new(validation_error("json_invalid", INVALID_BODY.to_owned())))
}

fn contract_message(error: ContractError) -> String {
    match error {
        ContractError::Validation { message } => message,
        ContractError::Decode { source } => source.to_string(),
    }
}
