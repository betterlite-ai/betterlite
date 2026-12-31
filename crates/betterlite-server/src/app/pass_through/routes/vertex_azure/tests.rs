#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use tower::ServiceExt as _;

use super::live::live_deps;
use super::mount;
use super::vertex_deps::auth_parts;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::routes::tests::state_for;

const UPGRADE: [(&str, &str); 2] = [
    ("connection", "keep-alive, Upgrade"),
    ("upgrade", "websocket"),
];

fn pass_through() -> PassThroughState {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-b3629-master\n")
    .unwrap();
    PassThroughState::new(&state_for(&config)).unwrap()
}

fn bare(method: &str, path: &str, headers: &[(&str, &str)]) -> Request {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

async fn answered(app: &Router, request: Request) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

// with no auth layer the Live handler refuses for the key it reads, which only the upgrade arm asks for
#[tokio::test]
async fn registration_a_live_upgrade_reaches_the_live_route() {
    let app = mount(Router::new(), &pass_through());
    let (status, body) = answered(&app, bare("GET", "/vertex_ai/live", &UPGRADE)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("the request was not authenticated"), "{body}");
}

// with no auth layer the aiplatform handler refuses for its missing AuthContext, which only that handler extracts
#[rstest]
#[case::plain_get("GET", &[])]
#[case::plain_post("POST", &[])]
#[case::upgrade_post("POST", &UPGRADE)]
#[case::upgrade_without_connection("GET", &[("upgrade", "websocket")])]
#[tokio::test]
async fn registration_a_plain_live_request_reaches_the_aiplatform_route(
    #[case] method: &str,
    #[case] headers: &[(&str, &str)],
) {
    let app = mount(Router::new(), &pass_through());
    let live = answered(&app, bare(method, "/vertex_ai/live", headers)).await;
    let catch_all = answered(&app, bare(method, "/vertex_ai/other", headers)).await;
    assert_eq!(live.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(live.1.contains("AuthContext"), "{}", live.1);
    assert_eq!(live, catch_all);
}

// LiteLLM caches Vertex tokens at module level, so the Live route and the HTTP routes read one router and one credential loader
#[test]
fn registration_live_and_http_share_the_credential_router_and_token_state() {
    let ps = pass_through();
    let live = live_deps(&ps);
    let http = auth_parts(&ps);
    assert!(Arc::ptr_eq(&live.credentials, &ps.ports.credentials.router));
    assert!(Arc::ptr_eq(&live.credentials, &ps.registries.credentials));
    assert!(Arc::ptr_eq(&live.tokens, &ps.ports.live.tokens));
    assert!(Arc::ptr_eq(&live_deps(&ps).tokens, &live.tokens));
    assert!(ptr::addr_eq(
        Arc::as_ptr(&http.executor),
        Arc::as_ptr(&ps.ports.live.executor)
    ));
    assert!(Arc::ptr_eq(&http.clock, &ps.ports.live.clock));
    assert!(Arc::ptr_eq(&live.model_cost, &ps.model_cost));
    assert!(live.models.is_some());
}
