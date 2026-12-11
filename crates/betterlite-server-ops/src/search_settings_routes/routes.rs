use super::{
    decode::{SearchKind, decode_search_settings},
    service,
    state::SearchState,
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
    kind: SearchKind,
    state: SearchState,
    overlay: Arc<dyn ConfigOverlayPort>,
}
pub fn router(state: SearchState, overlay: Arc<dyn ConfigOverlayPort>) -> Router {
    let mut result = Router::new();
    for kind in [
        SearchKind::Semantic,
        SearchKind::WebSearch,
        SearchKind::ToolSearch,
    ] {
        let route = RouteState {
            kind,
            state: state.clone(),
            overlay: Arc::clone(&overlay),
        };
        result = result.merge(
            Router::new()
                .route(&format!("/get/{}", kind.endpoint()), get(read))
                .route(&format!("/update/{}", kind.endpoint()), patch(update))
                .with_state(route),
        );
    }
    result.layer(DefaultBodyLimit::max(0x0010_0000))
}
async fn read(State(route): State<RouteState>, caller: Option<Extension<AuthContext>>) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    match service::read(&route.state, route.overlay.as_ref(), route.kind).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}
async fn update(
    State(route): State<RouteState>,
    caller: Option<Extension<AuthContext>>,
    bytes: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let settings = match decode_search_settings(&bytes, route.kind) {
        Ok(settings) => settings,
        Err(error) => return error.into_response(),
    };
    match service::update(
        &route.state,
        route.overlay.as_ref(),
        &context.principal,
        route.kind,
        &settings,
    )
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(error) => error.into_response(),
    }
}
