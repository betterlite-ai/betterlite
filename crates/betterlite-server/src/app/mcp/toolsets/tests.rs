#![cfg(test)]

use std::collections::BTreeMap;
use std::slice;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_config::types::Config;
use betterlite_mcp::allowed_union::CacheValue;
use betterlite_mcp::toolset_cache::{CachedToolset, ToolsetCache as _};
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_mcp::mcp_toolsets_and_sessions::TOOLSET_PATH;
use rstest::rstest;
use tower::ServiceExt as _;

use super::cache::AuthToolsetCache;
use crate::auth::route_match::admit;
use crate::routes::tests::{ReplicaPair, router, state_for, state_over};

const NAME: &str = "toolset_name:curated";
const OTHER: &str = "toolset_perms:unrelated";
const RESPONSE_LIMIT: usize = 0x0001_0000;
const CREATE: &str = r#"{"toolset_name":"curated","description":"before","tools":[{"server_id":"files","tool_name":"read"}]}"#;

// the route gate answers 404 for a path no area admits, before any toolset handler runs
#[rstest]
#[case::create("POST", "/v1/mcp/toolset")]
#[case::list("GET", "/v1/mcp/toolset")]
#[case::update("PUT", "/v1/mcp/toolset")]
#[case::detail("GET", "/v1/mcp/toolset/toolset-1")]
#[case::remove("DELETE", "/v1/mcp/toolset/toolset-1")]
fn the_route_gate_admits_every_toolset_path(#[case] method: &str, #[case] route: &str) {
    admit(route, method).unwrap();
}

pub(super) fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-test-master}")
    .unwrap()
}

pub(super) async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    expected: StatusCode,
) -> Bytes {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer sk-test-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let bytes = to_bytes(answer.into_body(), RESPONSE_LIMIT).await.unwrap();
    assert_eq!(status, expected, "{method} {path} {bytes:?}");
    bytes
}

#[rstest]
#[case::post("POST", TOOLSET_PATH, CREATE)]
#[case::get("GET", TOOLSET_PATH, "")]
#[case::put("PUT", TOOLSET_PATH, r#"{"toolset_id":"test-id"}"#)]
#[case::detail("GET", "/v1/mcp/toolset/test-id", "")]
#[case::delete("DELETE", "/v1/mcp/toolset/test-id", "")]
#[tokio::test]
async fn each_handler_runs_behind_key_auth(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let unauthorized = app.clone().oneshot(request).await.unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let response = send(&app, method, path, body, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(
        &*response,
        br#"{"detail":{"error":"Database not connected. Connect a database to your proxy"}}"#
    );
}

async fn prime(cache: &AuthToolsetCache, permissions: &str) {
    let value = CacheValue::Permissions(BTreeMap::from([(
        String::from("files"),
        vec![String::from("read")],
    )]));
    cache
        .cache
        .async_set(Some(permissions), &value, WriteOptions::default())
        .await
        .unwrap();
    assert!(cache.cache.get(permissions, true).is_some());
    cache.set(NAME, &CachedToolset::NotFound, 60.0_f64).await;
    assert_eq!(cache.get(NAME).await, Some(CachedToolset::NotFound));
}

async fn create(app: &Router) -> MCPToolset {
    let body = send(app, "POST", TOOLSET_PATH, CREATE, StatusCode::CREATED).await;
    let created: MCPToolset = serde_json::from_slice(&body).unwrap();
    assert_eq!(created.description.as_deref(), Some("before"));
    assert_eq!(created.tools.len(), 1);
    let list = send(app, "GET", TOOLSET_PATH, "", StatusCode::OK).await;
    let rows: Vec<MCPToolset> = serde_json::from_slice(&list).unwrap();
    assert_eq!(rows.as_slice(), slice::from_ref(&created));
    created
}

#[tokio::test]
async fn put_and_delete_report_the_missing_toolset_after_deletion() {
    let pair = ReplicaPair::open().await;
    let state = state_over(&config(), Some(pair.stores.clone()));
    let app = router(state, Router::new(), Router::new());
    let id = create(&app).await.toolset_id;
    let item_url = format!("{TOOLSET_PATH}/{id}");
    let deleted = send(&app, "DELETE", &item_url, "", StatusCode::ACCEPTED).await;
    assert!(deleted.is_empty());

    let expected = format!(r#"{{"detail":{{"error":"Toolset '{id}' not found."}}}}"#);
    let patch = format!(r#"{{"toolset_id":"{id}","toolset_name":"renamed"}}"#);
    let update = send(&app, "PUT", TOOLSET_PATH, &patch, StatusCode::NOT_FOUND).await;
    assert_eq!(&*update, expected.as_bytes());
    let repeat = send(&app, "DELETE", &item_url, "", StatusCode::NOT_FOUND).await;
    assert_eq!(&*repeat, expected.as_bytes());
    pair.close().await;
}

#[tokio::test]
async fn mounted_writes_evict_shared_toolset_entries() {
    let pair = ReplicaPair::open().await;
    let state = state_over(&config(), Some(pair.stores.clone()));
    let cache = AuthToolsetCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    let app = router(state, Router::new(), Router::new());
    prime(&cache, OTHER).await;
    let created = create(&app).await;
    assert!(cache.cache.get(OTHER, true).is_none());
    assert_eq!(cache.get(NAME).await, None);
    let id = created.toolset_id;
    let key = format!("toolset_perms:{id},other");
    prime(&cache, OTHER).await;
    prime(&cache, &key).await;
    let patch = format!(r#"{{"toolset_id":"{id}","description":null,"tools":[]}}"#);
    let updated = send(&app, "PUT", TOOLSET_PATH, &patch, StatusCode::OK).await;
    let row: MCPToolset = serde_json::from_slice(&updated).unwrap();
    assert_eq!(row.toolset_name, "curated");
    assert_eq!(row.description, None);
    assert!(row.tools.is_empty());
    assert_eq!(cache.get(NAME).await, None);
    assert!(cache.cache.get(&key, true).is_none());
    assert!(cache.cache.get(OTHER, true).is_some());
    let item_url = format!("{TOOLSET_PATH}/{id}");
    let detail = send(&app, "GET", &item_url, "", StatusCode::OK).await;
    assert_eq!(serde_json::from_slice::<MCPToolset>(&detail).unwrap(), row);
    prime(&cache, &key).await;
    let deleted = send(&app, "DELETE", &item_url, "", StatusCode::ACCEPTED).await;
    assert!(deleted.is_empty());
    assert_eq!(cache.get(NAME).await, None);
    assert!(cache.cache.get(&key, true).is_none());
    assert!(cache.cache.get(OTHER, true).is_some());
    let listed = send(&app, "GET", TOOLSET_PATH, "", StatusCode::OK).await;
    assert_eq!(&*listed, b"[]");
    pair.close().await;
}

#[tokio::test]
async fn mounted_reads_only_return_granted_rows() {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"
        INSERT INTO "LiteLLM_MCPToolsetTable" (toolset_id, toolset_name)
        VALUES ('allowed', 'public-tools'), ('denied', 'private-tools');
        INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, mcp_toolsets)
        VALUES ('limited', ARRAY['allowed']);
    "#,
    )
    .await;
    let state = state_over(&config(), Some(pair.stores.clone()));
    let app = router(state, Router::new(), Router::new());
    let caller = caller_through_key_stage(
        r#"{"user_id":"reader","user_role":"internal_user","object_permission_id":"limited"}"#,
    );
    let request = Request::get(TOOLSET_PATH)
        .extension(caller.clone())
        .body(Body::empty())
        .unwrap();
    let listed = app.clone().oneshot(request).await.unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let bytes = to_bytes(listed.into_body(), RESPONSE_LIMIT).await.unwrap();
    let rows: Vec<MCPToolset> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].toolset_id, "allowed");
    let detail = Request::get("/v1/mcp/toolset/denied")
        .extension(caller)
        .body(Body::empty())
        .unwrap();
    let denied = app.oneshot(detail).await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    pair.close().await;
}
