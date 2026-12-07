use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{delete, patch};
use axum::{Json, Router};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::{AuthenticationFailure, authentication_error};

use super::delete::delete_organizations;
use super::state::OrganizationUpdateState;
use super::update::update_organization;

const UPDATE_PATH: &str = "/organization/update";
const DELETE_PATH: &str = "/organization/delete";

pub fn mount(state: Arc<OrganizationUpdateState>) -> Router {
    Router::new()
        .route(UPDATE_PATH, patch(update))
        .route(DELETE_PATH, delete(remove))
        .with_state(state)
}

async fn update(
    State(state): State<Arc<OrganizationUpdateState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    match update_organization(&state, &context.principal, &body).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn remove(
    State(state): State<Arc<OrganizationUpdateState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    match delete_organizations(&state, &context.principal, &body).await {
        Ok(rows) => Json(rows).into_response(),
        Err(error) => error.into_response(),
    }
}
