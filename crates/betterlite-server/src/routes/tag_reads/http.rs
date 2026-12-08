use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_auth::admitted_key;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::tag_reads::decode::{decode_tag_list_query, decode_tag_query};
use betterlite_server_management::tag_reads::error::TagReadError;
use betterlite_server_management::tag_reads::scope::TagReadCaller;
use betterlite_server_management::tag_reads::service::{info_tags, list_tags, tag_daily_activity};
use betterlite_server_management::tag_writes::decode::tag_info_from_value;
use betterlite_server_management::tag_writes::records::TagInfoRequest;
use betterlite_server_management::user_activity::query::QueryIssue;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::management_guards::caller::caller_has_admin_view;
use crate::routes::customer_validation::{contract_message, decode_json, validation_error};
use crate::tracing_routes::router::unauthenticated;

use super::TagReadState;

const INFO_PATH: &str = "/tag/info";
const LIST_PATH: &str = "/tag/list";
const DAILY_PATH: &str = "/tag/daily/activity";

pub(crate) fn mount(state: Arc<TagReadState>) -> Router {
    Router::new()
        .route(INFO_PATH, post(info_route))
        .route(LIST_PATH, get(list_route))
        .route(DAILY_PATH, get(daily_route))
        .with_state(state)
}

type Caller = Option<Extension<AuthContext>>;

const fn caller_auth(caller: Option<&Extension<AuthContext>>) -> Option<&UserAPIKeyAuth> {
    let Some(extension) = caller else {
        return None;
    };
    extension.0.principal.source_key.0.as_ref()
}

// user_api_key_dict's fields, read from the admitted key and the principal's admin roles.
fn tag_caller(context: &AuthContext, auth: &UserAPIKeyAuth) -> TagReadCaller {
    let identity = key_identity(auth);
    let current_api_key_hash = admitted_key::key_identity(auth)
        .token_hash
        .map(str::to_owned);
    TagReadCaller {
        user_id: identity.user_id,
        current_api_key_hash,
        user_role: identity.user_role,
        admin_view: caller_has_admin_view(&context.principal),
    }
}

// The admitted caller a tag read scopes its query to, or the 401 FastAPI's auth dependency answers first; the failure is boxed for result_large_err.
fn read_caller(authenticated: Caller) -> Result<TagReadCaller, Box<Response>> {
    let Some(Extension(context)) = authenticated else {
        return Err(Box::new(unauthenticated()));
    };
    let Some(auth) = context.principal.source_key.0.as_ref() else {
        return Err(Box::new(unauthenticated()));
    };
    Ok(tag_caller(&context, auth))
}

// Every tag read ends the same way: the JSON body on success, the error envelope otherwise.
fn json_or_error<T: Serialize>(result: Result<T, TagReadError>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn info_route(
    State(state): State<Arc<TagReadState>>,
    authenticated: Caller,
    body: Bytes,
) -> Response {
    if caller_auth(authenticated.as_ref()).is_none() {
        return unauthenticated();
    }
    // FastAPI answers a body that is not JSON with the json_invalid issue and a model failure as value_error.
    let document = match decode_json(&body) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let request: TagInfoRequest = match tag_info_from_value(&document) {
        Ok(request) => request,
        Err(error) => {
            return validation_error(
                "value_error",
                format!("Value error, {}", contract_message(error)),
            );
        }
    };
    let Some(store) = state.store.as_deref() else {
        return TagReadError::DatabaseNotConnected.into_response();
    };
    json_or_error(info_tags(store, request.names).await)
}

async fn list_route(
    State(state): State<Arc<TagReadState>>,
    authenticated: Caller,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let caller = match read_caller(authenticated) {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(store) = state.store.as_deref() else {
        return TagReadError::DatabaseNotConnected.into_response();
    };
    let query = decode_tag_list_query(raw_query.as_deref().unwrap_or("").as_bytes());
    json_or_error(list_tags(store, &caller, query).await)
}

async fn daily_route(
    State(state): State<Arc<TagReadState>>,
    authenticated: Caller,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let caller = match read_caller(authenticated) {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let query = match decode_tag_query(raw_query.as_deref().unwrap_or("").as_bytes()) {
        Ok(query) => query,
        Err(issues) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ValidationBody { detail: issues.0 }),
            )
                .into_response();
        }
    };
    let Some(store) = state.store.as_deref() else {
        return TagReadError::DatabaseNotConnected.into_response();
    };
    let Some(activity) = state.activity.as_deref() else {
        return TagReadError::DatabaseNotConnected.into_response();
    };
    json_or_error(tag_daily_activity(store, &caller, query, activity).await)
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<QueryIssue>,
}
