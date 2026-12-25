#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_server_base::auth_context::testing::master_caller;
use tower::ServiceExt as _;

use super::routes;
use crate::routes::tests::state_for;

#[tokio::test]
async fn setup_after_authentication() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list: [{model_name: m1, litellm_params: {model: openai/sora-2}}]")
    .unwrap();
    let state = state_for(&config);
    // The production pre-call step retains this handle for its stream options.
    let handle = &state.shared.router;
    let before = Arc::strong_count(handle);
    let app = routes(&state);
    assert_eq!(Arc::strong_count(handle), before);

    let path = "/videos/characters/char_9";
    let missing = Request::get(path).body(Body::empty()).unwrap();
    let denied = app.clone().oneshot(missing).await.unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(Arc::strong_count(handle), before);

    // Invalid JSON stops the authenticated request before any upstream call.
    let admitted = Request::get(path)
        .extension(master_caller())
        .body(Body::from("invalid"))
        .unwrap();
    let response = app.clone().oneshot(admitted).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(Arc::strong_count(handle) > before);
    drop(app);
    assert_eq!(Arc::strong_count(handle), before);
}
