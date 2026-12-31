use std::convert::Infallible;
use std::future::{Future, ready};
use std::pin::pin;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_management_mode::ManagementMode;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry::table::ServerTables as _;
use futures_util::FutureExt as _;
use rstest::rstest;
use tokio::sync::Notify;

use super::support::{
    ADMIN, Harness, MEMBER, REGISTRY_SERVER, SERVER_ONE, SourcesAnswer, call, capture, context,
    delete, get, post, server_uri,
};
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp_user_env_routes::router::USER_ENV_VARS_STATUS_PATH;

#[tokio::test]
async fn no_response_body_or_log_line_carries_a_stored_value() {
    let (captured, guard) = capture();
    let harness = Harness::new();
    let app = harness.router();
    let stored = call(
        app.clone(),
        post(
            &server_uri("srv-1"),
            Some(&context(MEMBER)),
            r#"{"values":{"TOKEN":"sk-live-secret"}}"#,
        ),
    )
    .await;
    assert_eq!(stored.status(), StatusCode::OK);
    let read = call(
        app.clone(),
        get(&server_uri("srv-1"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    harness.store().fail_reads();
    let failed = call(
        app.clone(),
        get(&server_uri("srv-1"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    drop(guard);
    assert!(!stored.text().contains("sk-live-secret"));
    assert!(!read.text().contains("sk-live-secret"));
    assert!(!failed.text().contains("sk-live-secret"));
    let logs = captured.text();
    assert!(logs.contains("the MCP user env vars request failed"));
    assert!(logs.contains("the per-user env vars could not be read or written"));
    assert!(!logs.contains("sk-live-secret"));
}

#[rstest]
#[case::read(get(&server_uri("srv-9"), Some(&context(ADMIN))))]
#[case::store(post(&server_uri("srv-9"), Some(&context(ADMIN)), r#"{"values":{"TOKEN":"new"}}"#))]
#[case::clear(delete(&server_uri("srv-9"), Some(&context(ADMIN))))]
#[tokio::test]
async fn a_server_removed_during_the_database_lookup_is_not_a_fallback(
    #[case] request: Request<Body>,
) {
    let harness = Harness::new()
        .delayed_miss()
        .with_registry_servers(vec![REGISTRY_SERVER]);
    let registry = harness.registry();
    let app = harness.router_over(Arc::clone(&registry));
    let mut response = pin!(call(app, request));
    assert!(response.as_mut().now_or_never().is_none());
    assert_eq!(harness.journal(), ["lookup:srv-9"]);
    *registry.try_write().unwrap() = Harness::new().servers();
    let reply = response.await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(harness.journal(), ["lookup:srv-9"]);
}

#[tokio::test]
async fn a_database_hit_does_not_wait_for_a_registry_reload() {
    let harness = Harness::new();
    let registry = harness.registry();
    let app = harness.router_over(Arc::clone(&registry));
    let writer = registry.write().await;
    let request = get(&server_uri("srv-1"), Some(&context(ADMIN)));
    let reply = call(app, request).now_or_never().unwrap();
    drop(writer);
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.text().contains("TOKEN"));
}

#[tokio::test]
async fn restricted_lists_leave_registry_reads_to_the_access_sources() {
    let harness = Harness::new().answering_from(SourcesAnswer::Servers(vec![SERVER_ONE]));
    let registry = harness.registry();
    let app = harness.router_over(Arc::clone(&registry));
    let writer = registry.write().await;
    let request = get(USER_ENV_VARS_STATUS_PATH, Some(&context(MEMBER)));
    let reply = call(app, request).now_or_never().unwrap();
    drop(writer);
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.text().contains("srv-1"));
    assert_eq!(
        harness.journal(),
        ["sources:contexts", "sources:tables", "bulk:user-1:srv-1"]
    );
}

struct LiveAccess {
    registry: SharedRegistry,
    resume: Notify,
}

impl ServerAccessCheck for LiveAccess {
    type Error = Infallible;

    async fn can_access(
        &self,
        _auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> Result<bool, Self::Error> {
        self.resume.notified().await;
        let live = self.registry.read().await;
        Ok(live.server_by_id(server_id, None).is_some())
    }
}

impl AccessibleServerSources for LiveAccess {
    type Error = Infallible;

    fn effective_auth_contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, Self::Error>> + Send {
        ready(Ok(vec![auth.clone()]))
    }

    async fn allowed_server_tables(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Vec<McpServerTable>, Self::Error> {
        self.resume.notified().await;
        Ok(self.registry.read().await.all_server_tables())
    }
}

#[rstest]
#[case::target(
    "/v1/mcp/server/srv-9/user-env-vars",
    ManagementMode::Restricted,
    MEMBER
)]
#[case::list(USER_ENV_VARS_STATUS_PATH, ManagementMode::Restricted, MEMBER)]
#[case::restricted_key(
    USER_ENV_VARS_STATUS_PATH,
    ManagementMode::ViewAll,
    r#"{"user_id":"user-1","allowed_routes":["/v1/mcp/user-env-vars/status"]}"#
)]
#[tokio::test]
async fn a_queued_writer_runs_before_the_access_port_reads_again(
    #[case] path: &str,
    #[case] mode: ManagementMode,
    #[case] caller: &str,
) {
    let server = r#"{"server_id":"srv-9","name":"registry","transport":"http","env_vars":[{"name":"TOKEN","scope":"user"}],"static_headers":{"X-Token":"${TOKEN}"}}"#;
    let harness = Harness::new()
        .in_mode(mode)
        .unknown_server()
        .with_registry_servers(vec![server]);
    let registry = harness.registry();
    let access = Arc::new(LiveAccess {
        registry: Arc::clone(&registry),
        resume: Notify::new(),
    });
    let app = harness.router_with(
        Arc::clone(&registry),
        Arc::clone(&access),
        Arc::clone(&access),
    );
    let mut request = pin!(call(app, get(path, Some(&context(caller)))));
    // An independent reader keeps the writer queued even when the route has released its own guard.
    let reader = registry.read().await;
    assert!(request.as_mut().now_or_never().is_none());
    let mut writer = pin!(registry.write());
    assert!(writer.as_mut().now_or_never().is_none());
    access.resume.notify_one();
    assert!(request.as_mut().now_or_never().is_none());
    drop(reader);
    drop(
        writer
            .now_or_never()
            .expect("the route must release its read guard"),
    );
    let reply = request.now_or_never().unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let body = reply.text();
    assert!(body.contains("srv-9"));
    assert!(body.contains("TOKEN"));
}
