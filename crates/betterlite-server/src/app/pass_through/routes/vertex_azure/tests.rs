#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret;
use tower::ServiceExt as _;

use super::live::live_deps;
use super::mount;
use super::vertex_deps::vertex_deps;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::routes::tests::state_for;

const UPGRADE: [(&str, &str); 2] = [
    ("connection", "keep-alive, Upgrade"),
    ("upgrade", "websocket"),
];

const MASTER_KEY_CONFIG: &str = "general_settings:\n  master_key: sk-b3629-master\n";

fn configured(yaml: &str) -> PassThroughState {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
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
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG));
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
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG));
    let live = answered(&app, bare(method, "/vertex_ai/live", headers)).await;
    let catch_all = answered(&app, bare(method, "/vertex_ai/other", headers)).await;
    assert_eq!(live.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(live.1.contains("AuthContext"), "{}", live.1);
    assert_eq!(live, catch_all);
}

// LiteLLM caches Vertex tokens at module level, so the Live route and the HTTP routes read one router and one credential loader
#[tokio::test]
async fn registration_live_and_http_share_the_credential_router_and_token_state() {
    let ps = configured(MASTER_KEY_CONFIG);
    let live = live_deps(&ps);
    let routes = vertex_deps(&ps);
    assert!(Arc::ptr_eq(&routes.resolution.model_cost, &ps.model_cost));
    let http = routes.auth;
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

// the HTTP routes read each configured endpoint's headers map, where a caller key header is named
#[tokio::test]
async fn registration_http_auth_parts_keep_each_configured_headers_map() {
    let ps = configured(concat!(
        "general_settings:\n",
        "  master_key: sk-b3629-master\n",
        "  pass_through_endpoints:\n",
        "    - path: /first\n",
        "      target: http://127.0.0.1:9/first\n",
        "      headers:\n",
        "        litellm_user_api_key: x-first-key\n",
        "    - path: /second\n",
        "      target: http://127.0.0.1:9/second\n",
    ));
    let expected = IndexMap::from([(
        "litellm_user_api_key".to_owned(),
        Json::Text("x-first-key".to_owned()),
    )]);
    let http = vertex_deps(&ps).auth;
    assert_eq!(http.endpoint_headers, vec![expected]);
    assert_eq!(
        http.master_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-b3629-master")
    );
}
