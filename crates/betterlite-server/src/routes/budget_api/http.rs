use std::fmt::Display;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::key_policy_fields::model_budget::validate_model_max_budget;
use betterlite_server_management::proxy_request_contracts::budget::{
    BudgetDeleteRequest, BudgetNewRequest, BudgetRequest,
};
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::error::BudgetApiError;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode};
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
        .route(NEW_BUDGET_PATH, post(budget_route))
        .route(UPDATE_BUDGET_PATH, post(budget_route))
        .route(INFO_BUDGET_PATH, post(budget_route))
        .route(DELETE_BUDGET_PATH, post(budget_route))
        .route(SETTINGS_BUDGET_PATH, get(budget_route))
        .route(LIST_BUDGET_PATH, get(budget_route))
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

enum WriteRequest {
    Create(BudgetNewRequest),
    Update(BudgetNewRequest),
    Info(BudgetRequest),
    Delete(BudgetDeleteRequest),
}

fn validation_error<E>(error: &E) -> Response
where
    E: Display + ?Sized,
{
    let body = ValidationBody {
        detail: error.to_string(),
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

fn authenticated_caller(auth: Option<Extension<AuthContext>>) -> Result<Caller, Box<Response>> {
    let Some(Extension(context)) = auth else {
        return Err(Box::new(authentication_error(
            &AuthenticationFailure::Missing,
        )));
    };
    Caller::from_principal(&context.principal)
        .map_err(|error| Box::new(BudgetApiError::Caller(error).into_response()))
}

// Each POST path binds its own request contract; only the four registered paths reach this function.
fn decode_write(path: &str, value: &JsonValue) -> Result<WriteRequest, Box<Response>> {
    match path {
        NEW_BUDGET_PATH => new_budget(value).map(WriteRequest::Create),
        UPDATE_BUDGET_PATH => new_budget(value).map(WriteRequest::Update),
        INFO_BUDGET_PATH => BudgetRequest::from_value(value)
            .map(WriteRequest::Info)
            .map_err(|error| Box::new(validation_error(&error))),
        _ => BudgetDeleteRequest::from_value(value)
            .map(WriteRequest::Delete)
            .map_err(|error| Box::new(validation_error(&error))),
    }
}

// FastAPI parses model_max_budget into BudgetConfig before the handler, so a wrong-typed entry is a 422.
fn new_budget(value: &JsonValue) -> Result<BudgetNewRequest, Box<Response>> {
    let request =
        BudgetNewRequest::from_value(value).map_err(|error| Box::new(validation_error(&error)))?;
    validate_model_max_budget(request.model_max_budget.as_ref().map(|payload| &payload.0))
        .map_err(|error| Box::new(validation_error(&error)))?;
    Ok(request)
}

fn reset_clock(state: &BudgetApiState) -> BudgetResetClock<'_> {
    BudgetResetClock {
        now: Utc::now(),
        settings: &state.reset,
        database: &state.database,
    }
}

fn respond<T>(result: Result<T, BudgetApiError>) -> Response
where
    T: Serialize,
{
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn budget_route(
    State(state): State<Arc<BudgetApiState>>,
    authenticated: Option<Extension<AuthContext>>,
    uri: Uri,
    Query(query): Query<BudgetSettingsQuery>,
    body: Bytes,
) -> Response {
    let caller = match authenticated_caller(authenticated) {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let context = BudgetContext {
        store: state.store.as_deref(),
        caller: &caller,
    };
    if uri.path() == SETTINGS_BUDGET_PATH || uri.path() == LIST_BUDGET_PATH {
        return read_budget(&context, uri.path(), query).await;
    }
    write_budget(&context, &state, uri.path(), &body).await
}

async fn read_budget(
    context: &BudgetContext<'_>,
    path: &str,
    query: BudgetSettingsQuery,
) -> Response {
    if path == SETTINGS_BUDGET_PATH {
        let Some(budget_id) = query.budget_id else {
            return validation_error("budget_id: field required");
        };
        return respond(context.settings(&budget_id).await);
    }
    respond(context.list().await)
}

async fn write_budget(
    context: &BudgetContext<'_>,
    state: &BudgetApiState,
    path: &str,
    body: &[u8],
) -> Response {
    let value: JsonValue = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(error) => return validation_error(&error),
    };
    let request = match decode_write(path, &value) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let clock = reset_clock(state);
    match request {
        WriteRequest::Create(new_budget) => {
            respond(context.write(ValuesMode::Create, new_budget, &clock).await)
        }
        WriteRequest::Update(changes) => {
            respond(context.write(ValuesMode::Update, changes, &clock).await)
        }
        WriteRequest::Info(ids) => respond(context.info(ids).await),
        WriteRequest::Delete(removal) => respond(context.delete(removal).await),
    }
}
