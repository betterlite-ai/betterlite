use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;

use crate::coordination_redis_routes::errors::RouteError;
use crate::coordination_redis_routes::read;
use crate::coordination_redis_routes::reply::{ADMIN_REQUIRED, decode_settings, object_detail};
use crate::coordination_redis_routes::save;
use crate::coordination_redis_routes::state::CoordinationRedisRoutesState;
use crate::coordination_redis_routes::test_connection;

const CHANGED_BY_HEADER: &str = "litellm-changed-by";

pub fn router(state: CoordinationRedisRoutesState) -> Router {
    Router::new()
        .route(
            "/coordination_redis/settings",
            get(get_settings).post(update_settings),
        )
        .route("/coordination_redis/settings/test", post(test_settings))
        .with_state(state)
}

// GET accepts the admin-view predicate; both POSTs require the exact proxy_admin role.
async fn get_settings(
    State(state): State<CoordinationRedisRoutesState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    if !caller_has_admin_view(&context.principal) {
        return object_detail(StatusCode::FORBIDDEN, ADMIN_REQUIRED);
    }
    match read::settings_response(&state).await {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(error) => RouteError::Read(error).into_response(),
    }
}

async fn update_settings(
    State(state): State<CoordinationRedisRoutesState>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    // FastAPI validates the body before the handler runs its proxy-admin check.
    let settings = match decode_settings(&body, state.settings.as_ref()) {
        Ok(settings) => settings,
        Err(error) => return error.into_response(),
    };
    if !context.principal.roles.contains(&Role::PlatformAdmin) {
        return object_detail(StatusCode::FORBIDDEN, ADMIN_REQUIRED);
    }
    let changed_by = changed_by_header(&headers);
    match save::save(&state, &context.principal, &settings, changed_by.as_deref()).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn test_settings(
    State(state): State<CoordinationRedisRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let settings = match decode_settings(&body, state.settings.as_ref()) {
        Ok(settings) => settings,
        Err(error) => return error.into_response(),
    };
    if !context.principal.roles.contains(&Role::PlatformAdmin) {
        return object_detail(StatusCode::FORBIDDEN, ADMIN_REQUIRED);
    }
    match test_connection::checked_connection(&state, &settings).await {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(error) => error.into_response(),
    }
}

// Starlette decodes header bytes as latin-1, so every byte becomes one character.
fn changed_by_header(headers: &HeaderMap) -> Option<String> {
    headers.get(CHANGED_BY_HEADER).map(|value| {
        value
            .as_bytes()
            .iter()
            .copied()
            .map(char::from)
            .collect::<String>()
    })
}
