#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tower::ServiceExt as _;

use super::generation::load;
use super::{mount, mount_public};
use crate::routes::tests::router;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-b8770-master";

// a server whose startup counted 47 spend log rows and whose boot environment turns the SSO debug pair on
fn server_state() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("general_settings:\n  master_key: {MASTER_KEY}\n"))
    .unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::from([("ENABLE_SSO_DEBUG".to_owned(), "true".to_owned())]),
    )
    .unwrap();
    memory.spend_logs_row_count = Arc::new(|| 47);
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

// the full router over that server, with B063's settings loaded first
async fn application() -> Router {
    let state = server_state();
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

#[rstest]
#[case::login_entry("/sso/key/generate")]
#[case::debug_login("/sso/debug/login")]
#[tokio::test]
async fn public_routes_need_no_key(#[case] path: &str) {
    let (status, body) = get(application().await, path, None).await;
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

// each mount alone on an empty router: the public one serves the login entry, the keyed one the status routes
#[tokio::test]
async fn each_mount_carries_its_own_sso_router() {
    let state = server_state();
    load(&state).await.unwrap();
    let public = mount_public(Router::new(), &state);
    let keyed = mount(Router::new(), &state);
    let (entry, page) = get(public.clone(), "/sso/key/generate", None).await;
    assert_ne!(entry, StatusCode::UNAUTHORIZED, "{page}");
    assert_ne!(entry, StatusCode::NOT_FOUND, "{page}");
    let (readiness, error) = get(keyed.clone(), "/sso/readiness", None).await;
    assert_eq!(readiness, StatusCode::UNAUTHORIZED, "{error}");
    assert_eq!(
        get(public, "/sso/readiness", None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(keyed, "/sso/key/generate", None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn unloaded_sso_leaves_the_public_mount_empty() {
    let mounted = mount_public(Router::new(), &server_state());
    let (status, _) = get(mounted, "/sso/key/generate", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
