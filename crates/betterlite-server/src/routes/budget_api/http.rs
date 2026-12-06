use std::fmt::Display;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::proxy_request_contracts::ContractError;
use betterlite_server_management::proxy_request_contracts::budget::{
    BudgetDeleteRequest, BudgetNewRequest, BudgetRequest,
};
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::error::BudgetApiError;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::state::BudgetApiState;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};

const NEW_BUDGET_PATH: &str = "/budget/new";
const UPDATE_BUDGET_PATH: &str = "/budget/update";
const INFO_BUDGET_PATH: &str = "/budget/info";
const DELETE_BUDGET_PATH: &str = "/budget/delete";
const SETTINGS_BUDGET_PATH: &str = "/budget/settings";
const LIST_BUDGET_PATH: &str = "/budget/list";

pub(crate) fn mount(state: Arc<BudgetApiState>) -> Router {
    Router::new()
        .route(NEW_BUDGET_PATH, post(create_budget))
        .route(UPDATE_BUDGET_PATH, post(update_budget))
        .route(INFO_BUDGET_PATH, post(info_budget))
        .route(DELETE_BUDGET_PATH, post(delete_budget))
        .route(SETTINGS_BUDGET_PATH, get(budget_settings))
        .route(LIST_BUDGET_PATH, get(list_budget))
        .with_state(state)
}

// FastAPI's 422 body for an unreadable body, as the other management routes answer a decode failure.
#[derive(Serialize)]
struct ValidationBody {
    detail: String,
}

#[derive(Debug, Deserialize)]
struct BudgetSettingsQuery {
    budget_id: Option<String>,
}

fn validation_error(error: impl Display) -> Response {
    let body = ValidationBody {
        detail: error.to_string(),
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

fn authenticated_caller(authenticated: Option<Extension<AuthContext>>) -> Result<Caller, Response> {
    let Some(Extension(context)) = authenticated else {
        return Err(authentication_error(&AuthenticationFailure::Missing));
    };
    Caller::from_principal(&context.principal)
        .map_err(|error| BudgetApiError::Caller(error).into_response())
}

// The caller and typed request every write route needs before it runs.
fn prepare<T>(
    authenticated: Option<Extension<AuthContext>>,
    body: &Bytes,
    contract: fn(&JsonValue) -> Result<T, ContractError>,
) -> Result<(Caller, T), Response> {
    let caller = authenticated_caller(authenticated)?;
    let value: JsonValue = serde_json::from_slice(body).map_err(validation_error)?;
    let request = contract(&value).map_err(validation_error)?;
    Ok((caller, request))
}

fn reset_clock(state: &BudgetApiState) -> BudgetResetClock<'_> {
    BudgetResetClock {
        now: Utc::now(),
        settings: &state.reset,
        database: &state.database,
    }
}

fn respond<T: Serialize>(result: Result<T, BudgetApiError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn create_budget(
    State(state): State<Arc<BudgetApiState>>,
    authenticated: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let (caller, request) = match prepare(authenticated, &body, BudgetNewRequest::from_value) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let context = BudgetContext {
        store: state.store.as_deref(),
        caller: &caller,
    };
    respond(context.create(request, &reset_clock(&state)).await)
}

async fn update_budget(
    State(state): State<Arc<BudgetApiState>>,
    authenticated: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let (caller, request) = match prepare(authenticated, &body, BudgetNewRequest::from_value) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let context = BudgetContext {
        store: state.store.as_deref(),
        caller: &caller,
    };
    respond(context.update(request, &reset_clock(&state)).await)
}

async fn info_budget(
    State(state): State<Arc<BudgetApiState>>,
    authenticated: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let (caller, request) = match prepare(authenticated, &body, BudgetRequest::from_value) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let context = BudgetContext {
        store: state.store.as_deref(),
        caller: &caller,
    };
    respond(context.info(request).await)
}

async fn delete_budget(
    State(state): State<Arc<BudgetApiState>>,
    authenticated: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let (caller, request) = match prepare(authenticated, &body, BudgetDeleteRequest::from_value) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let context = BudgetContext {
        store: state.store.as_deref(),
        caller: &caller,
    };
    respond(context.delete(request).await)
}

async fn budget_settings(
    State(state): State<Arc<BudgetApiState>>,
    authenticated: Option<Extension<AuthContext>>,
    Query(query): Query<BudgetSettingsQuery>,
) -> Response {
    let caller = match authenticated_caller(authenticated) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Some(budget_id) = query.budget_id else {
        return validation_error("budget_id: field required");
    };
    let context = BudgetContext {
        store: state.store.as_deref(),
        caller: &caller,
    };
    respond(context.settings(&budget_id).await)
}

async fn list_budget(
    State(state): State<Arc<BudgetApiState>>,
    authenticated: Option<Extension<AuthContext>>,
) -> Response {
    let caller = match authenticated_caller(authenticated) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let context = BudgetContext {
        store: state.store.as_deref(),
        caller: &caller,
    };
    respond(context.list().await)
}
