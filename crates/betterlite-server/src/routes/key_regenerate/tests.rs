#![cfg(test)]

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_context_sources::router_settings::MAX_ROUTER_SETTINGS_BYTES;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_server_base::auth_context::AuthContext;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[tokio::test]
async fn regenerate_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let composition = Slot::composed(&state.auth_key_lookup).expect("the slot composes");
    let shared = Arc::clone(&composition.invalidation);
    let shared_cache = Arc::clone(&composition.cache);
    let collabs = super::wiring::collaborators(&state, None);
    let invalidation = collabs
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
    let cache = collabs
        .cache
        .as_ref()
        .expect("the route reads the shared cache");
    assert!(Arc::ptr_eq(cache, &shared_cache));
}

fn admin_context() -> AuthContext {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","auth_method":"api_key"}"#,
    )
    .unwrap();
    AuthContext { principal }
}

#[tokio::test]
async fn oversized_router_settings_are_rejected_before_decode() {
    let state = state_for(&shared_config());
    let oversized = format!(
        r#"{{"key":"sk-target","router_settings":{{"weights":{{"g":{{"d":1}}}},"pad":"{}"}}}}"#,
        "x".repeat(MAX_ROUTER_SETTINGS_BYTES)
    );
    let app = super::routes(&state)
        .layer(Extension(admin_context()))
        .layer(Extension(TaskTracker::new()));
    let request = Request::post("/key/regenerate")
        .header("content-type", "application/json")
        .body(Body::from(oversized))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        text.contains("router settings exceed one MiB"),
        "got {text}"
    );
}
