#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::error::Error as _;
use std::iter::successors;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::middleware::from_fn;
use axum::routing::get;
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::ManagedRowsDecodeError;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_mcp::allowed_union::{CacheValue, ToolsetCache as _};
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::request_headers::raw_headers::DuplicateAuthorization;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use betterlite_mcp::wire_compat::errors::ServerListError;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_management::management_effects::fixtures::harness::{
    default_auth, parent_span,
};
use betterlite_server_mcp::mcp::catalog_guard::guard::{
    GuardrailCallContext, GuardrailCallType, GuardrailHook as _,
};
use betterlite_server_mcp::mcp::catalog_views::ports::{CatalogDatabase as _, CatalogHealth as _};
use betterlite_server_mcp::mcp::submission_review::{
    CatalogFetchError, CatalogFetcher as _, DbReads as _, ManagementTracing as _,
    RegistryReload as _, RegistryView as _,
};
use betterlite_server_mcp::mcp_toolsets_and_sessions::RequestParentSpan;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::{ManagementSpanHooks, SpanHookKind};
use futures_util::stream;
use rstest::rstest;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{Tracing, fetch_failure, routes, with_parent};
use crate::api::mcp_rest_tools::error::{ToolFetchError, ToolListError};
use crate::api::mcp_rest_tools::ports::{FaultTag, ListFault};
use crate::app::mcp::catalog::services;
use crate::app::mcp::rest::tools::{Ports, list_state};
use crate::app::mcp::state::McpState;
use crate::app::mcp::toolsets::cache::AuthToolsetCache;
use crate::app::tests::master_key_config;
use crate::routes::tests::{router, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

const DOCS: &str = r#"{"server_id":"docs","server_name":"docs_search","transport":"http","url":"https://mcp.example.test/mcp","allow_all_keys":true}"#;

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
    let app = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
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
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&master_key_config(), Some(stores.clone()));
    state.shared.mcp_registry.attach_database(stores).unwrap();
    state
}

#[rstest]
#[case::catalog("GET", "")]
#[case::register("POST", "/register")]
#[case::reject("PUT", "/docs/reject")]
#[case::approve("PUT", "/docs/approve")]
#[case::submissions("GET", "/submissions")]
#[case::pin("POST", "/docs/pin")]
#[case::unpin("DELETE", "/docs/pin")]
#[case::literal_delete("DELETE", "/health")]
#[case::delete_register("DELETE", "/register")]
#[case::delete_submissions("DELETE", "/submissions")]
#[tokio::test(start_paused = true)]
async fn stalled_bodies_expire_before_auth_finishes(#[case] method: &str, #[case] suffix: &str) {
    let app = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
    let request = Request::builder()
        .method(method)
        .uri(format!("/v1/mcp/server{suffix}"))
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from_stream(stream::pending::<
            Result<Bytes, Infallible>,
        >()))
        .unwrap();
    let response = timeout(Duration::from_secs(31), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
}

#[rstest]
#[case::get_register("GET", "register")]
#[case::get_import("GET", "import")]
#[case::delete_register("DELETE", "register")]
#[case::delete_submissions("DELETE", "submissions")]
#[case::delete_health("DELETE", "health")]
#[tokio::test]
async fn literal_routes_preserve_server_ids(#[case] method: &str, #[case] id: &str) {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let catalog = services(&state, &McpState::shared(&state));
    let app = router(state, Router::new(), Router::new());
    let payload = DOCS
        .replace("docs", id)
        .replace("https://mcp.example.test", "http://127.0.0.1:9");
    review(&app, "POST", "", &payload).await;
    assert!(catalog.server(id).await.unwrap().is_some());
    let unauthenticated = Request::builder()
        .method(method)
        .uri(format!("/v1/mcp/server/{id}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(unauthenticated).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = review(&app, method, &format!("/{id}"), "").await;
    if method == "GET" {
        let row: McpServerTable = serde_json::from_slice(&body).unwrap();
        assert_eq!(row.server_id, id);
    } else {
        assert!(catalog.server(id).await.unwrap().is_none());
    }
    db.close().await;
}

#[tokio::test]
async fn access_groups_ignore_transport_and_secret_decoding() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_MCPServerTable"
           (server_id, server_name, url, mcp_access_groups, static_headers, approval_status, transport)
           VALUES ('one', 'one', 'https://one.test', ARRAY['public'], '{}', 'active', 'http'),
                  ('two', 'two', 'https://two.test', ARRAY['staff'], '"unreadable-ciphertext"', 'active', 'sse'),
                  ('three', 'three', 'https://three.test', ARRAY['draft','public'], '{}', 'draft', 'http'),
                  ('four', 'four', 'https://four.test', ARRAY['future'], '{}', 'active', 'unknown'),
                  ('five', 'five', 'https://five.test', NULL, '{}', 'active', 'http')"#,
    )
    .await;
    let state = database_state(&db);
    let catalog = services(&state, &McpState::shared(&state));
    assert!(matches!(
        catalog.server("two").await.unwrap_err(),
        McpTableError::Decode(ManagedRowsDecodeError::SecretMap(_))
    ));
    let app = router(state, Router::new(), Router::new());
    let request = Request::get("/v1/mcp/access_groups")
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"access_groups":["draft","future","public","staff"]}"#
    );
    db.close().await;
}

async fn review(app: &Router, method: &str, suffix: &str, body: &str) -> Bytes {
    let request = Request::builder()
        .method(method)
        .uri(format!("/v1/mcp/server{suffix}"))
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(status.is_success(), "{method} {suffix} {status} {bytes:?}");
    bytes
}

async fn reject(app: &Router, body: &str) -> McpServerTable {
    let response = review(app, "PUT", "/docs/reject", body).await;
    let row: McpServerTable = serde_json::from_slice(&response).unwrap();
    assert_eq!(row.approval_status.as_deref(), Some("rejected"));
    row
}

#[tokio::test]
async fn review_writes_reload_the_registry_serving_the_catalog() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let registry = &state.shared.mcp_registry.servers;
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    review(&app, "POST", "", DOCS).await;
    let catalog = services(&state, &McpState::shared(&state));
    let stored = catalog.get_mcp_server("docs").await.unwrap().unwrap();
    assert_eq!(stored.server_id, "docs");
    let tool =
        serde_json::from_str(r#"{"description":"Find documents","input_schema":{}}"#).unwrap();
    let pins = BTreeMap::from([("search".to_owned(), tool)]);
    let pinned = catalog
        .set_mcp_server_pinned_tools("docs", Some(&pins), "reviewer")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pinned.server_id, "docs");
    assert!(pinned.pinned_tools.as_ref().unwrap().contains_key("search"));
    review(&app, "GET", "/submissions", "").await;
    review(&app, "DELETE", "/docs/pin", "").await;
    let unpinned = catalog.server("docs").await.unwrap().unwrap();
    assert!(unpinned.pinned_tools.is_none());
    let rejected = reject(&app, r#"{"review_notes":"revise"}"#).await;
    assert_eq!(rejected.review_notes.as_deref(), Some("revise"));
    assert!(registry.read().await.server_by_id("docs", None).is_none());
    let approved = review(&app, "PUT", "/docs/approve", "").await;
    let active: McpServerTable = serde_json::from_slice(&approved).unwrap();
    assert_eq!(active.approval_status.as_deref(), Some("active"));
    assert!(registry.read().await.server_by_id("docs", None).is_some());
    let result = review(&app, "GET", "", "").await;
    let rows: Vec<McpServerTable> = serde_json::from_slice(&result).unwrap();
    assert_eq!(rows.first().unwrap().server_id, "docs");
    let retained = reject(&app, "{}").await;
    assert_eq!(retained.review_notes.as_deref(), Some("revise"));
    db.close().await;
}

fn listing_cause(error: &CatalogFetchError) -> &ToolListError {
    successors(error.source(), |&cause| cause.source())
        .find_map(|cause| cause.downcast_ref::<ToolListError>())
        .unwrap()
}

#[test]
fn pin_errors_retain_http_details_and_hide_internal_failures() {
    let exception = fetch_failure(ToolListError::Access(RestAccessError::Http {
        status: 400,
        detail: RestDetail::Text("duplicate header".to_owned()),
    }));
    assert!(matches!(
        &exception,
        CatalogFetchError::Exception {
            status: StatusCode::BAD_REQUEST,
            message,
            ..
        } if message == "duplicate header"
    ));
    assert!(matches!(
        listing_cause(&exception),
        ToolListError::Access(RestAccessError::Http { status: 400, .. })
    ));
    let other = ToolListError::Access(RestAccessError::Port("internal".to_owned()));
    let failure = fetch_failure(other);
    assert_eq!(
        failure.to_string(),
        "the upstream tool catalog could not be fetched"
    );
    assert!(matches!(
        listing_cause(&failure),
        ToolListError::Access(RestAccessError::Port(reason)) if reason == "internal"
    ));
}

#[test]
fn pin_failure_preserves_the_upstream_listing_fault() {
    let listed = ServerListError {
        server_name: "internal".to_owned(),
        fault: ListFault {
            tag: FaultTag::Timeout,
            status_code: Some(504),
        },
    };
    let failure = fetch_failure(ToolListError::Fetch(ToolFetchError::Listed(listed.clone())));
    assert!(matches!(failure, CatalogFetchError::Failed { .. }));
    assert!(!failure.to_string().contains(&listed.server_name));
    assert!(matches!(
        listing_cause(&failure),
        ToolListError::Fetch(ToolFetchError::Listed(original)) if original == &listed
    ));
}

#[tokio::test]
async fn registration_approval_evicts_the_submitters_cached_ids() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let mcp = McpState::shared(&state);
    let cache = AuthToolsetCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    let key = "byom_submitted_servers:alice";
    cache
        .set(key, CacheValue::Submitted(Vec::new()), 60)
        .await
        .unwrap();
    let caller = caller_through_key_stage(
        r#"{"user_id":"alice","team_id":"docs-team","user_role":"internal_user"}"#,
    );
    let registration = routes(&state, &mcp).layer(Extension(caller));
    let created = review(&registration, "POST", "/register", DOCS).await;
    let pending: McpServerTable = serde_json::from_slice(&created).unwrap();
    assert_eq!(pending.approval_status.as_deref(), Some("pending_review"));
    assert_eq!(pending.submitted_by.as_deref(), Some("alice"));
    let catalog = services(&state, &mcp);
    let summary = catalog.get_mcp_submissions().await.unwrap();
    assert_eq!(summary.pending_review, 1);
    assert_eq!(summary.items.first().unwrap().server_id, "docs");
    let stored = catalog.server("docs").await.unwrap().unwrap();
    assert_eq!(stored.server_id, "docs");
    assert!(catalog.server_by_id("docs").await.is_none());
    assert_eq!(
        cache.get(key).await.unwrap(),
        Some(CacheValue::Submitted(Vec::new()))
    );
    let app = router(state, Router::new(), Router::new());
    review(&app, "PUT", "/docs/approve", "").await;
    assert!(catalog.server_by_id("docs").await.is_some());
    assert_eq!(cache.get(key).await.unwrap(), None);
    db.close().await;
}

#[tokio::test]
async fn credential_lookup_intersects_user_and_requested_servers() {
    let db = AgentDatabase::start().await;
    let state = database_state(&db);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    review(&app, "POST", "", DOCS).await;
    db.run(
        r#"INSERT INTO "LiteLLM_MCPUserCredentials" (id,user_id,server_id,credential_b64)
    VALUES ('one','alice','docs',encode('byok','base64'))"#,
    )
    .await;
    let catalog = services(&state, &McpState::shared(&state));
    let ids = ["docs".to_owned()];
    let found = catalog.credential_server_ids("alice", &ids).await.unwrap();
    assert_eq!(found, BTreeSet::from(["docs".to_owned()]));
    assert!(
        catalog
            .credential_server_ids("bob", &ids)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        catalog
            .credential_server_ids("alice", &["other".to_owned()])
            .await
            .unwrap()
            .is_empty()
    );
    db.close().await;
}

#[tokio::test]
async fn pin_uses_live_server_and_rejects_duplicate_authorization_before_fetch() {
    let state = state_for(&master_key_config());
    let catalog = services(&state, &McpState::shared(&state));
    let mut row: McpServerTable = serde_json::from_str(DOCS).unwrap();
    catalog.add_server(&row).await.unwrap();
    let server = catalog.server_by_id("docs").await.unwrap();
    let (parts, _body) = Request::post("/v1/mcp/server/docs/pin")
        .header(header::AUTHORIZATION, "Bearer one")
        .header(header::AUTHORIZATION, "Bearer two")
        .body(Body::empty())
        .unwrap()
        .into_parts();
    let error = catalog
        .fetch_pinnable(&server, &parts, &default_auth().unwrap())
        .await
        .unwrap_err();
    let CatalogFetchError::Exception {
        status,
        message,
        source,
    } = error
    else {
        panic!("expected duplicate Authorization to fail before discovery");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message, "Multiple Authorization headers are not allowed");
    assert!(
        successors(source.source(), |&cause| cause.source())
            .any(|cause| cause.is::<DuplicateAuthorization>())
    );
    row.approval_status = Some("rejected".to_owned());
    catalog.update(&row).await.unwrap();
    assert!(catalog.server_by_id("docs").await.is_none());
}

#[derive(Default)]
struct Recorder(Mutex<Vec<SpanHookKind>>);

#[async_trait]
impl ManagementSpanHooks for Recorder {
    async fn record(
        &self,
        kind: SpanHookKind,
        payload: &ManagementPayload,
        parent: Option<&LiveSpan>,
    ) {
        assert!(parent.is_some());
        assert_eq!(payload.route, "register_mcp_server");
        self.0.lock().unwrap().push(kind);
    }
}

#[tokio::test]
async fn legacy_hooks_see_the_request_parent_only_during_dispatch() {
    let hooks = Arc::new(Recorder::default());
    let tracing = Arc::new(Tracing(Some(Arc::<Recorder>::clone(&hooks))));
    let parent = parent_span();
    let expected = parent.context.clone();
    let endpoint = get(move || async move {
        let span = tracing.parent_span(&default_auth().unwrap()).unwrap();
        assert_eq!(span.context, expected);
        let payload = ManagementPayload {
            route: "register_mcp_server".to_owned(),
            request_data: BTreeMap::new(),
            response: None,
            exception: None,
            start_time: SpanTime::Missing,
            end_time: SpanTime::Missing,
        };
        tracing.emit_success(&payload, Some(&span)).await;
        tracing.emit_failure(&payload, Some(&span)).await;
    });
    let app = Router::new()
        .route("/", endpoint)
        .route_layer(from_fn(with_parent));
    let request = Request::get("/")
        .extension(RequestParentSpan(parent))
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::OK);
    let seen = hooks.0.lock().unwrap();
    assert_eq!(
        seen.as_slice(),
        [SpanHookKind::Success, SpanHookKind::Failure]
    );
    drop(seen);
    assert!(
        Tracing(None)
            .parent_span(&default_auth().unwrap())
            .is_none()
    );
}
