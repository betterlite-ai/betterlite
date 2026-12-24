#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tower::ServiceExt as _;

use super::generation::load;
use crate::routes::router;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-b8770-master";

// the full router over a server whose startup counted 47 spend log rows, with B063's settings loaded first
async fn application() -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("general_settings:\n  master_key: {MASTER_KEY}\n"))
    .unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    memory.spend_logs_row_count = Arc::new(|| 47);
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ));
    load(&state).await.unwrap();
    router(state, Router::new(), Router::new())
}

async fn get(app: Router, path: &str, key: Option<&str>) -> (StatusCode, String) {
    let mut request = Request::builder().uri(path);
    if let Some(token) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn login_entry_needs_no_key() {
    let (status, body) = get(application().await, "/sso/key/generate", None).await;
    assert_ne!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_ne!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn readiness_needs_a_key() {
    let (status, body) = get(application().await, "/sso/readiness", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test]
async fn ui_settings_count_the_startup_rows() {
    let (status, body) = get(
        application().await,
        "/sso/get/ui_settings",
        Some(MASTER_KEY),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(r#""NUM_SPEND_LOGS_ROWS":47"#), "{body}");
}
