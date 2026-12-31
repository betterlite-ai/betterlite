#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_server_mcp::mcp::catalog_guard::guard::{
    GuardrailCallContext, GuardrailCallType, GuardrailHook as _,
};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_server_ops::server_registries::mcp::{McpRegistry, McpRegistryInputs};
use tower::ServiceExt as _;

use crate::routes::tests::{executor_and_shared, router};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

use super::fetch_failure;
use crate::api::mcp_rest_tools::error::ToolListError;
use crate::app::mcp::rest::tools::{Ports, list_state};
use crate::app::mcp::state::McpState;
use crate::routes::tests::state_for;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use betterlite_server_mcp::mcp::submission_review::CatalogFetchError;

#[tokio::test]
async fn pin_scan_uses_the_caller_and_shared_registry() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load("general_settings: {mcp_client_side_auth_header_name: x-docs-auth}")
        .unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let data = serde_json::from_str(r#"{"user_id":"reviewer"}"#).unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap();
    let listing = list_state(Arc::new(ports), Some(&auth));
    assert!(Arc::ptr_eq(
        &listing.registry,
        &state.shared.mcp_registry.servers
    ));
    assert_eq!(listing.scan.client_side_auth_header_name, "x-docs-auth");
    let context = GuardrailCallContext {
        call_type: GuardrailCallType::ListMcpTools,
        guardrails_only: true,
        tool_name: "lookup",
        server_name: "docs",
        rate_limit_server_name: "docs",
        caller: None,
        headers: &BTreeMap::new(),
        description: "Search documents",
        input_schema: &BTreeMap::new(),
    };
    let result = listing.hook.pre_call_hook(context).await.unwrap().unwrap();
    assert_eq!(
        result.get("user_api_key_user_id"),
        Some(&JsonValue::String("reviewer".to_owned()))
    );
}

#[tokio::test]
async fn submissions_require_a_key_before_database_validation() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-master}")
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let path = "/v1/mcp/server/submissions";
    let request = Request::get(path).body(Body::empty()).unwrap();
    let missing = app.clone().oneshot(request).await.unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    let keyed = Request::get(path)
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(keyed).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert!(
        std::str::from_utf8(&bytes)
            .unwrap()
            .contains("Database not connected")
    );
}

fn database_state(db: &AgentDatabase) -> Arc<ServerState> {
    let lookup = BTreeMap::from([("LITELLM_SALT_KEY".to_owned(), "review-salt".to_owned())]);
    let config = ConfigLoader { lookup }
        .load("general_settings: {master_key: sk-master}")
        .unwrap();
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let (executor, mut shared) =
        executor_and_shared(&config, BTreeMap::new(), Some(stores.clone()));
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

async fn review(app: &Router, method: &str, suffix: &str, body: &'static str) -> Bytes {
    let request = Request::builder()
        .method(method)
        .uri(format!("/v1/mcp/server{suffix}"))
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    assert!(status.is_success(), "{method} {suffix} {status} {bytes:?}");
    bytes
}

#[tokio::test]
async fn review_writes_reload_the_registry_serving_the_catalog() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let registry = &state.shared.mcp_registry.servers;
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    review(&app,"POST","",r#"{"server_id":"docs","server_name":"docs_search","transport":"http","url":"https://mcp.example.test/mcp","allow_all_keys":true}"#).await;
    review(&app, "GET", "/submissions", "").await;
    review(&app, "DELETE", "/docs/pin", "").await;
    let rejected = review(&app, "PUT", "/docs/reject", r#"{"review_notes":"revise"}"#).await;
    let row: McpServerTable = serde_json::from_slice(&rejected).unwrap();
    assert_eq!(row.approval_status.as_deref(), Some("rejected"));
    assert!(registry.read().await.server_by_id("docs", None).is_none());
    let approved = review(&app, "PUT", "/docs/approve", "").await;
    let active: McpServerTable = serde_json::from_slice(&approved).unwrap();
    assert_eq!(active.approval_status.as_deref(), Some("active"));
    assert!(registry.read().await.server_by_id("docs", None).is_some());
    let result = review(&app, "GET", "", "").await;
    let rows: Vec<McpServerTable> = serde_json::from_slice(&result).unwrap();
    assert_eq!(rows.first().unwrap().server_id, "docs");
    db.close().await;
}

#[test]
fn pin_errors_retain_http_details_and_hide_internal_failures() {
    let exception = ToolListError::Access(RestAccessError::Http {
        status: 400,
        detail: RestDetail::Text("duplicate header".to_owned()),
    });
    assert!(
        matches!(fetch_failure(exception),CatalogFetchError::Exception{ status: StatusCode::BAD_REQUEST,message,.. } if message=="duplicate header")
    );
    let other = ToolListError::Access(RestAccessError::Port("internal".to_owned()));
    assert!(matches!(
        fetch_failure(other),
        CatalogFetchError::Failed { .. }
    ));
}
