#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::ptr;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::access::{AccessError, AccessReadError};
use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_mcp::ui_session::UiSessionError;
use betterlite_prompts::arguments::json::Json;
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use betterlite_server_mcp::mcp::catalog_views::ports::{
    CatalogClock as _, CatalogConnections, CatalogHealth as _, ToolLister as _,
};
use chrono::Local;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{ListingError, LocalClock, list_catalog};
use crate::app::mcp::catalog::access::health_targets;
use crate::app::mcp::catalog::services;
use crate::app::mcp::state::McpState;
use crate::app::tests::master_key_config;
use crate::routes::tests::{router, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;

fn application() -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-mcp-master, enable_mcp_registry: true}")
    .unwrap();
    router(state_for(&config), Router::new(), Router::new())
}

#[rstest]
#[case::registry("registry.json?client=chat", StatusCode::OK)]
#[case::servers("server", StatusCode::UNAUTHORIZED)]
#[case::server("server/registry.json", StatusCode::UNAUTHORIZED)]
#[case::health("server/health", StatusCode::UNAUTHORIZED)]
#[case::groups("access_groups", StatusCode::UNAUTHORIZED)]
#[case::tools("tools", StatusCode::UNAUTHORIZED)]
#[case::ip("network/client-ip", StatusCode::UNAUTHORIZED)]
#[case::discover("discover", StatusCode::UNAUTHORIZED)]
#[case::openapi("openapi-registry", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn only_registry_is_public(#[case] path: &str, #[case] status: StatusCode) {
    let request = Request::get(format!("/v1/mcp/{path}"))
        .body(Body::empty())
        .unwrap();
    let response = application().oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
}

#[rstest]
#[case::servers("server", "[]")]
#[case::listing("tools", r#"{"tools":[]}"#)]
#[tokio::test]
async fn master_can_read_catalog(#[case] path: &str, #[case] expected: &str) {
    let request = Request::get(format!("/v1/mcp/{path}"))
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .body(Body::empty())
        .unwrap();
    let response = application().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(&*bytes, expected.as_bytes());
}

#[tokio::test]
async fn tool_listing_sends_only_auth_and_returns_dumped_tools() {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let tools = list_catalog(&auth, |call| {
        assert!(ptr::addr_eq(call.headers.auth.unwrap(), &raw const auth));
        assert!(call.names.is_none());
        assert!(call.client_ip.is_none());
        assert!(call.headers.scope.is_none());
        assert!(call.headers.per_server.is_none());
        assert!(call.headers.fallback.is_none());
        assert!(call.headers.oauth.is_none());
        assert!(call.headers.raw.is_empty());
        assert!(!call.proxy_mode);
        let tool =
            serde_json::from_str(r#"{"name":"docs","title":"Search","inputSchema":{}}"#).unwrap();
        ready(Ok(AggregateToolListing {
            tools: vec![tool],
            outcomes: Vec::new(),
        }))
    })
    .await
    .unwrap();
    assert_eq!(tools.len(), 1);
    let tool = tools.first().unwrap();
    assert_eq!(tool.name, "docs");
    assert_eq!(
        tool.extra.get("title"),
        Some(&Json::Text("Search".to_owned()))
    );
    let names = ["annotations", "_meta", "icons", "outputSchema", "execution"];
    assert_eq!(
        names.map(|name| tool.extra.get(name)),
        [Some(&Json::Null); 5]
    );
}

#[test]
fn health_targets_keep_requested_order_and_exclude_checked_and_denied() {
    let allowed = ["one", "two", "three"].map(str::to_owned);
    let checked = BTreeSet::from(["two".to_owned()]);
    let requested = ["denied", "three", "two", "one"].map(str::to_owned);
    assert_eq!(
        health_targets(&allowed, Some(&requested), &checked),
        ["three", "one"]
    );
    assert_eq!(health_targets(&allowed, None, &checked), ["one", "three"]);
    assert_eq!(
        health_targets(&allowed, Some(&[]), &checked),
        ["one", "three"]
    );
}

#[tokio::test]
async fn health_batches_use_live_grants_and_skip_already_checked_servers() {
    let state = state_for(&master_key_config());
    let mcp = McpState::shared(&state);
    let catalog = services(&state, &mcp);
    let row = serde_json::from_str(
        r#"{"server_id":"docs","server_name":"docs","transport":"http","url":"http://127.0.0.1:9/docs"}"#,
    )
    .unwrap();
    catalog.add_server(&row).await.unwrap();
    let admin = master_caller().principal.source_key.0.unwrap();
    let checked = BTreeSet::new();
    let allowed = catalog
        .with_health_and_teams(Some(&admin), None, &checked)
        .await;
    assert_eq!(allowed.first().unwrap().server_id, "docs");
    let done = BTreeSet::from(["docs".to_owned()]);
    assert!(
        catalog
            .with_health_and_teams(Some(&admin), None, &done)
            .await
            .is_empty()
    );
    assert!(
        catalog
            .with_health_and_teams(None, None, &checked)
            .await
            .is_empty()
    );
    let all = catalog.with_health_unfiltered(None).await;
    assert_eq!(all.first().unwrap().server_id, "docs");
    assert_eq!(
        catalog.check_server("docs").await.unwrap().server_id,
        "docs"
    );
}

#[tokio::test]
async fn team_grants_and_connected_apps_use_the_live_registry() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id,mcp_servers)
              VALUES ('docs-policy', ARRAY['docs']);
              INSERT INTO "LiteLLM_UserTable" (user_id,user_role,object_permission_id)
              VALUES ('alice','internal_user','docs-policy');
              INSERT INTO "LiteLLM_TeamTable" (team_id,object_permission_id)
              VALUES ('readers','docs-policy');"#,
    )
    .await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&master_key_config(), Some(stores));
    let mcp = McpState::shared(&state);
    let config = serde_json::from_str(
        r#"{"docs":{"server_id":"docs","url":"https://docs.test/mcp","transport":"http"}}"#,
    )
    .unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&config, None)
        .await
        .unwrap();
    check_reachability(&mcp).await;
    let request = Request::get("/v1/mcp/server?team_id=readers")
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let app = router(state, Router::new(), Router::new());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let rows: Vec<McpServerTable> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(rows.first().unwrap().server_id, "docs");
    db.close().await;
}

async fn check_reachability(mcp: &McpState) {
    let callers = mcp.identity.callers.as_ref().unwrap();
    let session = caller_through_key_stage(r#"{"user_id":"alice","team_id":"litellm-dashboard"}"#);
    let key = session.principal.source_key.0.unwrap();
    let connected = callers.reachable_server_ids(&key).await.unwrap();
    assert_eq!(connected, BTreeSet::from(["docs".to_owned()]));
    let admin = master_caller().principal.source_key.0.unwrap();
    assert!(
        callers
            .reachable_server_ids(&admin)
            .await
            .unwrap()
            .is_empty()
    );
}

struct FailedAccess;

#[async_trait]
impl CatalogConnections for FailedAccess {
    async fn reachable_server_ids(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<BTreeSet<String>, AccessError> {
        Err(AccessError::Read(AccessReadError::Failed(
            "offline".to_owned(),
        )))
    }
}

#[tokio::test]
async fn connection_port_retains_the_original_access_failure() {
    let connections: &dyn CatalogConnections<UiSessionError> = &FailedAccess;
    let key = master_caller().principal.source_key.0.unwrap();
    let error = connections.reachable_server_ids(&key).await.unwrap_err();
    assert!(
        matches!(error, UiSessionError::Access(AccessError::Read(AccessReadError::Failed(reason))) if reason == "offline")
    );
}

#[test]
fn health_fallback_uses_process_local_time() {
    let before = Local::now().naive_local();
    let stamp = LocalClock.now_local();
    let after = Local::now().naive_local();
    assert!((before..=after).contains(&stamp));
}

#[tokio::test]
async fn unavailable_discovery_is_distinct_from_an_empty_catalog() {
    let state = state_for(&master_key_config());
    let mut catalog = services(&state, &McpState::shared(&state));
    let auth = master_caller().principal.source_key.0.unwrap();
    assert!(catalog.list_tools(&auth).await.unwrap().is_empty());
    Arc::get_mut(&mut catalog).unwrap().tools = None;
    let failure = catalog.list_tools(&auth).await.unwrap_err();
    assert!(matches!(failure, ListingError::Unavailable));
}
