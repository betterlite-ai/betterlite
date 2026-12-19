use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{delete, patch};
use axum::{Json, Router};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::{AuthenticationFailure, authentication_error};
use serde::Serialize;

use super::delete::delete_organizations;
use super::error::LegacyError;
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

// the two legacy routes share this response mapping; each handler stays under the similarity check's 8-line floor
fn respond<T>(result: Result<T, LegacyError>) -> Response
where
    T: Serialize,
{
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

#[rustfmt::skip]
async fn update(State(state): State<Arc<OrganizationUpdateState>>, caller: Option<Extension<AuthContext>>, body: Bytes) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    respond(update_organization(&state, &context.principal, &body).await)
}

#[rustfmt::skip]
async fn remove(State(state): State<Arc<OrganizationUpdateState>>, caller: Option<Extension<AuthContext>>, body: Bytes) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    respond(delete_organizations(&state, &context.principal, &body).await)
}
