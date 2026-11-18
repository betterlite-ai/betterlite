use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_db::postgres_store::session::PostgresStore;
use serde::Serialize;

use super::directory;
use super::error::{ScimDirectoryError, directory_failure, query_failure};
use super::query::{ScimListQuery, decode_scim_list_query};
use crate::auth::auth_identity::AuthContext;
use crate::scim_projections::content_type::set_scim_content_type;
use crate::scim_projections::error::ProjectionError;
use crate::tracing_routes::router::unauthenticated;

#[derive(Clone)]
struct ScimDirectoryState {
    store: Option<Arc<PostgresStore>>,
}

pub fn routes(store: Option<Arc<PostgresStore>>) -> Router {
    Router::new()
        .route("/scim/v2/Users", get(list_users))
        .route("/scim/v2/Users/{user_id}", get(get_user))
        .route("/scim/v2/Groups", get(list_groups))
        .route("/scim/v2/Groups/{group_id}", get(get_group))
        .with_state(ScimDirectoryState { store })
}

fn scim_response<T>(body: T) -> Response
where
    T: Serialize,
{
    let mut response = (StatusCode::OK, Json(body)).into_response();
    set_scim_content_type(&mut response);
    response
}

fn list_query(raw: Option<String>) -> Result<ScimListQuery, Response> {
    decode_scim_list_query(raw.unwrap_or_default().as_bytes())
        .map_err(|error| query_failure(&error))
}

async fn list_users(
    State(state): State<ScimDirectoryState>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw): RawQuery,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let query = match list_query(raw) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let Some(store) = state.store.as_deref() else {
        return directory_failure(&ScimDirectoryError::from(ProjectionError::NoDatabase));
    };
    match directory::list_users(store, &query).await {
        Ok(page) => scim_response(page),
        Err(error) => directory_failure(&error),
    }
}

async fn get_user(
    State(state): State<ScimDirectoryState>,
    caller: Option<Extension<AuthContext>>,
    Path(user_id): Path<String>,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let Some(store) = state.store.as_deref() else {
        return directory_failure(&ScimDirectoryError::from(ProjectionError::NoDatabase));
    };
    match directory::get_user(store, &user_id).await {
        Ok(user) => scim_response(user),
        Err(error) => directory_failure(&error),
    }
}

async fn list_groups(
    State(state): State<ScimDirectoryState>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw): RawQuery,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let query = match list_query(raw) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let Some(store) = state.store.as_deref() else {
        return directory_failure(&ScimDirectoryError::from(ProjectionError::NoDatabase));
    };
    match directory::list_groups(store, &query).await {
        Ok(page) => scim_response(page),
        Err(error) => directory_failure(&error),
    }
}

async fn get_group(
    State(state): State<ScimDirectoryState>,
    caller: Option<Extension<AuthContext>>,
    Path(group_id): Path<String>,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let Some(store) = state.store.as_deref() else {
        return directory_failure(&ScimDirectoryError::from(ProjectionError::NoDatabase));
    };
    match directory::get_group(store, &group_id).await {
        Ok(group) => scim_response(group),
        Err(error) => directory_failure(&error),
    }
}
