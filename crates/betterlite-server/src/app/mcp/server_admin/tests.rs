#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_server_mcp::mcp::oauth_caches::per_user::PerUserToken;
use betterlite_server_ops::server_registries::mcp::{McpRegistry, McpRegistryInputs};
use futures_util::{FutureExt as _, stream};
use rstest::rstest;
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use super::{WriteGuard, guard_write, is_admin_write};
use crate::app::mcp::state::McpState;
use crate::auth::route_match::admit;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{executor_and_shared, router, state_for};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

pub(super) const SERVER: &str = "/v1/mcp/server";
pub(super) const PUBLIC: &str = "/v1/mcp/make_public";
pub(super) const CREATE: &str = r#"{"server_id":"docs","server_name":"docs_search","transport":"http","url":"https://mcp.example.test/mcp","description":"before","allow_all_keys":true}"#;
const IMPORT: &str = "/v1/mcp/server/import";
const ITEM: &str = "/v1/mcp/server/docs";
const UPDATE: &str = r#"{"server_id":"docs","description":"after"}"#;
const MAX_REPLY: usize = 0x0020_0000;

pub(super) fn config() -> Config {
    let lookup = BTreeMap::from([("LITELLM_SALT_KEY".to_owned(), "test-salt".to_owned())]);
    ConfigLoader { lookup }
        .load("general_settings: {master_key: sk-mcp-master}")
        .unwrap()
}

pub(super) fn database_state(db: &AgentDatabase) -> Arc<ServerState> {
    let config = config();
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let (executor, mut shared) =
        executor_and_shared(&config, BTreeMap::new(), Some(stores.clone()));
    // startup builds the registry from the loaded config, so the stored globals decrypt with its cipher
    let registry = McpRegistry::new(McpRegistryInputs {
        config: &config,
        db: None,
        http: Arc::new(shared.http.clone()),
        environment: &shared.environment,
        tasks: shared.http.tracker.clone(),
    })
    .unwrap();
    registry.attach_database(stores).unwrap();
    shared.mcp_registry = Arc::new(registry);
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ))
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
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected, "{method} {path}");
    to_bytes(response.into_body(), MAX_REPLY).await.unwrap()
}

#[rstest]
#[case::create("POST", SERVER, CREATE)]
#[case::import("POST", IMPORT, r#"{"mcp_servers":[]}"#)]
#[case::update("PUT", SERVER, UPDATE)]
#[case::delete("DELETE", ITEM, "")]
#[case::publish("POST", PUBLIC, r#"{"mcp_server_ids":["docs"]}"#)]
#[tokio::test]
async fn every_write_requires_a_key(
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
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn only_the_publication_post_is_added_to_admission() {
    admit(PUBLIC, "POST").unwrap();
    admit(PUBLIC, "GET").unwrap_err();
    admit("/v1/mcp/make_public/extra", "POST").unwrap_err();
    admit("/v1/mcp/other", "PUT").unwrap_err();
}

#[test]
fn deadline_is_scoped_to_admin_writes() {
    assert!(is_admin_write(SERVER, "PUT"));
    assert!(is_admin_write("/v1/mcp/server/{server_id}", "DELETE"));
    assert!(!is_admin_write(SERVER, "GET"));
    assert!(!is_admin_write("/v1/mcp/server/{server_id}", "GET"));
    assert!(!is_admin_write("/v1/mcp/toolsets", "POST"));
}

#[tokio::test(start_paused = true)]
async fn authenticated_catalog_reads_keep_their_own_deadline() {
    let catalog = Router::new().route(
        SERVER,
        get(|| async {
            sleep(Duration::from_secs(31)).await;
            StatusCode::OK
        }),
    );
    let app = with_key_auth(catalog, &state_for(&config()));
    send(&app, "GET", SERVER, "", StatusCode::OK).await;
}

#[tokio::test]
async fn a_busy_publication_writer_only_blocks_publication() {
    let writer = Arc::new(Semaphore::new(0));
    let guard = WriteGuard {
        writer: Arc::clone(&writer),
        rules: Arc::new(PayloadRules::default()),
        algorithm: config().general_settings.cipher.algorithm,
    };
    let app = Router::new()
        .route(PUBLIC, post(|| async { StatusCode::ACCEPTED }))
        .route(SERVER, post(|| async { StatusCode::CREATED }))
        .route_layer(from_fn_with_state(guard, guard_write));
    let mut waiting = pin!(send(
        &app,
        "POST",
        PUBLIC,
        "{}",
        StatusCode::SERVICE_UNAVAILABLE
    ));
    assert!(waiting.as_mut().now_or_never().is_none());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    writer.close();
    waiting.await;
}

#[rstest]
#[case::submitted_by(r#"{"server_id":"docs","submitted_by":"alice"}"#, "submitted_by")]
#[case::submitted_at(r#"{"server_id":"docs","submitted_at":null}"#, "submitted_at")]
#[case::other(r#"{"server_id":"docs","extra_setting":false}"#, "extra_setting")]
#[tokio::test]
async fn put_names_unsupported_fields(#[case] body: &'static str, #[case] field: &str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let expected = format!(r#""loc":["body","{field}"]"#);
    assert!(str::from_utf8(&reply).unwrap().contains(&expected));
}

#[rstest]
#[case::create("POST", SERVER)]
#[case::import("POST", IMPORT)]
#[case::update("PUT", SERVER)]
#[case::delete("DELETE", ITEM)]
#[case::publish("POST", PUBLIC)]
#[tokio::test(start_paused = true)]
async fn stalled_upload_times_out_through_key_auth(#[case] method: &str, #[case] path: &str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let body = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap();
    let response = timeout(Duration::from_secs(31), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let bytes = to_bytes(response.into_body(), MAX_REPLY).await.unwrap();
    assert!(
        str::from_utf8(&bytes)
            .unwrap()
            .contains("request timed out")
    );
}

#[tokio::test]
async fn create_reaches_the_database_check_without_a_database() {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let body = send(
        &app,
        "POST",
        SERVER,
        CREATE,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        &*body,
        br#"{"detail":{"error":"Database not connected. Connect a database to your proxy"}}"#
    );
}

#[tokio::test]
async fn mounted_writes_share_servers_and_preserve_omitted_fields() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let registry = &state.shared.mcp_registry.servers;
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let created = send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    let row: McpServerTable = serde_json::from_slice(&created).unwrap();
    assert_eq!(row.alias.as_deref(), Some("docs_search"));
    assert!(registry.read().await.server_by_id("docs", None).is_some());

    let entries = r#"{"mcpServers":{"Docs Search":{"url":"https://mcp.example.test/other"}}}"#;
    let report = send(&app, "POST", IMPORT, entries, StatusCode::OK).await;
    assert_eq!(&*report, br#"{"imported":[],"skipped":[{"name":"Docs Search","reason":"An MCP server named 'Docs_Search' already exists."}],"errors":[]}"#);

    let updated = send(&app, "PUT", SERVER, UPDATE, StatusCode::ACCEPTED).await;
    let edited: McpServerTable = serde_json::from_slice(&updated).unwrap();
    assert_eq!(edited.description.as_deref(), Some("after"));
    assert_eq!(row.url, edited.url);
    assert_eq!(row.alias, edited.alias);
    assert!(edited.allow_all_keys.0);
    let deleted = send(&app, "DELETE", ITEM, "", StatusCode::ACCEPTED).await;
    assert!(deleted.is_empty());
    assert!(registry.read().await.server_by_id("docs", None).is_none());
    let absent = send(&app, "DELETE", ITEM, "", StatusCode::NOT_FOUND).await;
    assert_eq!(
        &*absent,
        br#"{"detail":{"error":"MCP Server not found, passed server_id=docs"}}"#
    );
    db.close().await;
}

#[tokio::test]
async fn a_failed_config_write_leaves_the_live_list_intact() {
    let state = state_for(&config());
    let registry = &state.shared.mcp_registry.servers;
    registry
        .write()
        .await
        .set_public_mcp_servers(vec!["before".to_owned()]);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let clear = r#"{"mcp_server_ids":[]}"#;
    let body = send(
        &app,
        "POST",
        PUBLIC,
        clear,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(body.starts_with(br#"{"detail":"the config file "#));
    assert_eq!(registry.read().await.public_mcp_servers(), ["before"]);
}

#[tokio::test]
async fn token_invalidation_follows_identity_changes_and_deletes() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let mcp = McpState::shared(&state);
    let cache = &mcp.tokens.caches.legacy;
    let app = router(state, Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    db.run(
        r#"INSERT INTO "LiteLLM_MCPUserCredentials" (id, user_id, server_id, credential_b64)
        VALUES ('first', 'amy', 'docs', encode('{"type":"oauth2"}', 'base64')),
               ('second', 'ben', 'docs', encode('byok', 'base64'))"#,
    )
    .await;
    let grant = |access_token| PerUserToken {
        access_token,
        ttl_seconds: 300,
        identity_binding_proof: None,
    };
    cache.set("amy", "docs", grant("first")).await;
    cache.set("ben", "docs", grant("second")).await;
    send(&app, "PUT", SERVER, UPDATE, StatusCode::ACCEPTED).await;
    assert!(cache.get("amy", "docs").await.is_some());
    let moved = r#"{"server_id":"docs","url":"https://mcp.example.test/moved"}"#;
    send(&app, "PUT", SERVER, moved, StatusCode::ACCEPTED).await;
    assert!(cache.get("amy", "docs").await.is_none());
    assert!(cache.get("ben", "docs").await.is_some());
    send(&app, "DELETE", ITEM, "", StatusCode::ACCEPTED).await;
    assert!(cache.get("ben", "docs").await.is_none());
    db.close().await;
}
