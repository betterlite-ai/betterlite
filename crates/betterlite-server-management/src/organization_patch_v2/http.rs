use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::patch;
use axum::{Json, Router};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::{AuthenticationFailure, authentication_error};
use serde::Serialize;

use super::request::decode_request;
use super::state::OrganizationPatchState;
use super::update_organization_v2;

const ORGANIZATION_PATH: &str = "/v2/organization/{organization_id}";

pub fn mount(state: Arc<OrganizationPatchState>) -> Router {
    Router::new()
        .route(ORGANIZATION_PATH, patch(update))
        .with_state(state)
}

#[derive(Serialize)]
struct ValidationBody {
    detail: String,
}

async fn update(
    State(state): State<Arc<OrganizationPatchState>>,
    Path(organization_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let request = match decode_request(&body) {
        Ok(request) => request,
        Err(error) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ValidationBody {
                    detail: error.to_string(),
                }),
            )
                .into_response();
        }
    };
    match update_organization_v2(&state, &context.principal, &organization_id, &request).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}
