use super::{
    decode::{SignupKind, decode_signup_defaults},
    error::SignupError,
    service::{get_defaults, patch_defaults},
    state::SignupState,
};
use crate::config_overlay_port::ConfigOverlayPort;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, State},
    response::{IntoResponse as _, Response},
    routing::{get, patch},
};
use betterlite_server_base::{auth_context::AuthContext, error_body::unauthenticated};
use std::sync::Arc;

#[derive(Clone)]
struct RouteState {
    kind: SignupKind,
    state: SignupState,
    overlay: Arc<dyn ConfigOverlayPort>,
}

pub fn router(state: SignupState, overlay: Arc<dyn ConfigOverlayPort>) -> Router {
    let mut routes = Router::new();
    for (kind, read, write, route_state, route_overlay) in [
        (
            SignupKind::User,
            "/get/internal_user_settings",
            "/update/internal_user_settings",
            state.clone(),
            Arc::clone(&overlay),
        ),
        (
            SignupKind::Team,
            "/get/default_team_settings",
            "/update/default_team_settings",
            state,
            overlay,
        ),
    ] {
        let route = RouteState {
            kind,
            state: route_state,
            overlay: route_overlay,
        };
        routes = routes.merge(
            Router::new()
                .route(read, get(read_defaults))
                .route(write, patch(write_defaults))
                .with_state(route),
        );
    }
    routes.layer(DefaultBodyLimit::max(0x0010_0000))
}

async fn read_defaults(
    State(route): State<RouteState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    match get_defaults(route.overlay.as_ref(), route.kind).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn write_defaults(
    State(route): State<RouteState>,
    caller: Option<Extension<AuthContext>>,
    bytes: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let defaults = match decode_signup_defaults(&bytes, route.kind) {
        Ok(defaults) => defaults,
        Err(error) => return SignupError::Decode(error).into_response(),
    };
    match patch_defaults(
        &route.state,
        route.overlay.as_ref(),
        &context.principal,
        &defaults,
    )
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}
