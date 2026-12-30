use axum::{
    Json, Router,
    extract::{Extension, State},
    http::header,
    response::{IntoResponse as _, Response},
    routing::get,
};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_server_base::{auth_context::AuthContext, error_body::unauthenticated};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, PoisonError, RwLock};

mod tests;

// B189 owns the pinned catalog; embedding that asset keeps packaged servers independent of the filesystem.
const CATALOG: &str = include_str!("../../betterlite-logging/tests/fixtures/callback_configs.json");

#[derive(Deserialize, Serialize)]
struct Selection {
    success: Vec<String>,
    failure: Vec<String>,
    success_and_failure: Vec<String>,
}

pub fn router(registry: Arc<RwLock<CallbackRegistry>>) -> Router {
    Router::new()
        .route("/callbacks/list", get(list))
        .route("/callbacks/configs", get(configs))
        .with_state(registry)
}

async fn list(
    State(registry): State<Arc<RwLock<CallbackRegistry>>>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let (selected, _) = registry
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .callback_groups();
    Json(Selection {
        success: selected.success,
        failure: selected.failure,
        success_and_failure: selected.success_and_failure,
    })
    .into_response()
}

async fn configs(caller: Option<Extension<AuthContext>>) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    ([(header::CONTENT_TYPE, "application/json")], CATALOG).into_response()
}
