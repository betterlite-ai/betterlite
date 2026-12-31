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
use betterlite_vertex::token_cache::key::CredentialKey;
use betterlite_vertex::token_cache::record::{CacheRecord, CredentialSnapshot};
use betterlite_vertex::token_cache::state::TokenState;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use tower::ServiceExt as _;

use super::live::live_deps;
use super::mount;
use super::vertex_deps::VertexHttp;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::auth_context::testing::master_caller;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::routes::tests::state_for;

const UPGRADE: [(&str, &str); 2] = [
    ("connection", "keep-alive, Upgrade"),
    ("upgrade", "websocket"),
];

const MASTER_KEY_CONFIG: &str = "general_settings:\n  master_key: sk-b3629-master\n";

const PROJECT: &str = "b3629-project";

const STORED_ENDPOINTS: &str = r#"[
    {"path": "/first", "target": "http://127.0.0.1:9/first", "headers": {"litellm_user_api_key": "x-first-key"}},
    {"path": "/second", "target": "http://127.0.0.1:9/second"}
]"#;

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

fn store_general_setting(ps: &PassThroughState, text: &str) {
    ps.routes
        .server
        .shared
        .config_sync
        .policy
        .general()
        .insert(PASS_THROUGH_FIELD, serde_json::from_str(text).unwrap())
        .unwrap();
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

// with a caller the routes get past their Path extractor, which refuses a second endpoint parameter, on every way in
#[tokio::test]
async fn registration_each_vertex_entry_hands_the_routes_one_endpoint_parameter() {
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG));
    let mut entries = Vec::new();
    for path in [
        "/vertex_ai/live",
        "/vertex-ai/live",
        "/vertex_ai/discovery/v1/live",
    ] {
        let mut request = bare("GET", path, &[]);
        request.extensions_mut().insert(master_caller());
        entries.push(answered(&app, request).await);
    }
    for (status, body) in &entries {
        assert!(!body.contains("path argument"), "{status} {body}");
        assert!(!body.contains("AuthContext"), "{status} {body}");
    }
    assert_eq!(entries.first(), entries.get(1));
}

// the hyphen alias reaches the same aiplatform handler as the underscore path
#[tokio::test]
async fn registration_the_hyphen_alias_reaches_the_aiplatform_route() {
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG));
    let alias = answered(&app, bare("GET", "/vertex-ai/other", &[])).await;
    let underscore = answered(&app, bare("GET", "/vertex_ai/other", &[])).await;
    assert_eq!(alias.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(alias, underscore);
}

// LiteLLM's Live route reads the module-level VertexBase, so a token in startup's cache is used and nothing loads; the offline loader would fail
#[tokio::test]
async fn registration_the_live_route_reuses_a_token_in_the_startup_cache() {
    let ps = configured(MASTER_KEY_CONFIG);
    let seeded = CredentialSnapshot {
        token: Some(SecretString::from("ya29.b3629-seeded")),
        state: Some(TokenState::Fresh),
        expires_at: None,
        expired: None,
        valid: None,
        quota_project_id: None,
        project_id: Some(PROJECT.to_owned()),
    };
    ps.registries.vertex_tokens.store_record(
        CredentialKey::new(None, Some(PROJECT)),
        CacheRecord::Paired {
            credential: Arc::new(seeded),
            project: Some(PROJECT.to_owned()),
        },
    );
    let live = live_deps(&ps);
    let access = live
        .tokens
        .get_access_token_async(None, Some(PROJECT))
        .await
        .unwrap();
    assert_eq!(access.token.expose_secret(), "ya29.b3629-seeded");
    assert_eq!(access.project, PROJECT);
    assert!(Arc::ptr_eq(&live.tokens, &ps.ports.live.tokens));
}

// the Live route and the HTTP routes read one credential router and one cost map
#[tokio::test]
async fn registration_live_and_http_share_the_credential_router_and_cost_map() {
    let ps = configured(MASTER_KEY_CONFIG);
    let live = live_deps(&ps);
    let routes = VertexHttp::new(&ps).request_deps();
    assert!(Arc::ptr_eq(&routes.resolution.model_cost, &ps.model_cost));
    assert!(Arc::ptr_eq(&live.credentials, &ps.ports.credentials.router));
    assert!(Arc::ptr_eq(&live.credentials, &ps.registries.credentials));
    assert!(Arc::ptr_eq(&live.model_cost, &ps.model_cost));
    assert!(live.models.is_some());
}

// _prepare_vertex_auth_headers builds its VertexBase per call, so each request's executor and SDK handles go when it ends
#[tokio::test]
async fn registration_each_http_request_drops_its_own_credential_executor() {
    let http = VertexHttp::new(&configured(MASTER_KEY_CONFIG));
    let first = http.request_deps();
    let second = http.request_deps();
    assert!(!ptr::addr_eq(
        Arc::as_ptr(&first.auth.executor),
        Arc::as_ptr(&second.auth.executor)
    ));
    let released = Arc::downgrade(&first.auth.executor);
    drop(first);
    assert!(released.upgrade().is_none());
}

// general_settings is read on each call, so a pass-through endpoint stored after mount names its caller key header
#[tokio::test]
async fn registration_http_auth_reads_endpoint_headers_stored_after_mount() {
    let ps = configured(MASTER_KEY_CONFIG);
    let http = VertexHttp::new(&ps);
    assert!(http.request_deps().auth.endpoint_headers.is_empty());
    store_general_setting(&ps, STORED_ENDPOINTS);
    let expected = IndexMap::from([(
        "litellm_user_api_key".to_owned(),
        Json::Text("x-first-key".to_owned()),
    )]);
    let auth = http.request_deps().auth;
    assert_eq!(auth.endpoint_headers, vec![expected]);
    assert_eq!(
        auth.master_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-b3629-master")
    );
}

// a stored value that is not a list of endpoints names no caller key header, as LiteLLM's isinstance check skips it
#[tokio::test]
async fn registration_http_auth_skips_a_stored_endpoint_value_that_is_not_a_list() {
    let ps = configured(MASTER_KEY_CONFIG);
    store_general_setting(&ps, r#""not a list""#);
    let http = VertexHttp::new(&ps);
    assert!(http.request_deps().auth.endpoint_headers.is_empty());
}
