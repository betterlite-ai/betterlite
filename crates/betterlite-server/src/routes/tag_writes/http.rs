use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::proxy_request_contracts::ContractError;
use betterlite_server_management::tag_writes::decode::{
    tag_delete_from_value, tag_request_from_value,
};
use betterlite_server_management::tag_writes::error::TagWriteError;
use betterlite_server_management::tag_writes::records::{TagDeleteRequest, TagRequest};
use betterlite_server_management::tag_writes::service::TagWriteService;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use chrono::Utc;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::routes::customer_validation::{contract_message, decode_json, validation_error};
use crate::sso_login_entry::response::detail;

use super::budget::SpendBudgetHandoff;
use super::state::TagWriteState;

const TAG_NEW_PATH: &str = "/tag/new";
const TAG_UPDATE_PATH: &str = "/tag/update";
const TAG_DELETE_PATH: &str = "/tag/delete";

pub(crate) fn mount(state: Arc<TagWriteState>) -> Router {
    Router::new()
        .route(TAG_NEW_PATH, post(tag_route))
        .route(TAG_UPDATE_PATH, post(tag_route))
        .route(TAG_DELETE_PATH, post(tag_route))
        .with_state(state)
}

async fn tag_route(
    State(state): State<Arc<TagWriteState>>,
    authenticated: Option<Extension<AuthContext>>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = authenticated else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let caller = match Caller::from_principal(&context.principal) {
        Ok(caller) => caller,
        Err(error) => return detail(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let handoff = SpendBudgetHandoff {
        budgets: state.budgets.as_deref(),
        table: &state.budget_table,
        caller: &caller,
        clock: BudgetResetClock {
            now: Utc::now(),
            settings: &state.reset,
            database: &state.database,
        },
    };
    let service = TagWriteService {
        store: state.store.as_deref(),
        cache: state.cache.as_ref(),
        deployments: state.deployments.as_ref(),
        budget: &handoff,
        router_configured: state.router_configured,
    };
    match uri.path() {
        TAG_NEW_PATH => create(&service, &caller, &body).await,
        TAG_UPDATE_PATH => update(&service, &body).await,
        TAG_DELETE_PATH => delete(&service, &body).await,
        _ => detail(StatusCode::NOT_FOUND, "Not Found"),
    }
}

async fn create(service: &TagWriteService<'_>, caller: &Caller, body: &[u8]) -> Response {
    let request = match decode_value(body, tag_request_from_value) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    respond(service.create(&request, caller.user_id.as_deref()).await)
}

async fn update(service: &TagWriteService<'_>, body: &[u8]) -> Response {
    let request: TagRequest = match decode_value(body, tag_request_from_value) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    respond(service.update(&request).await)
}

async fn delete(service: &TagWriteService<'_>, body: &[u8]) -> Response {
    let request: TagDeleteRequest = match decode_value(body, tag_delete_from_value) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    respond(service.delete(&request.name).await)
}

// FastAPI answers a body that is not JSON with the json_invalid issue and a model failure as value_error.
fn decode_value<T>(
    body: &[u8],
    from_value: fn(&JsonValue) -> Result<T, ContractError>,
) -> Result<T, Box<Response>> {
    let value = decode_json(body)?;
    from_value(&value).map_err(|error| {
        Box::new(validation_error(
            "value_error",
            format!("Value error, {}", contract_message(error)),
        ))
    })
}

fn respond<T>(result: Result<T, TagWriteError>) -> Response
where
    T: Serialize,
{
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => detail(StatusCode::INTERNAL_SERVER_ERROR, &error.detail()),
    }
}
