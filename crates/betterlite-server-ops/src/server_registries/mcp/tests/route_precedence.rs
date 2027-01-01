use std::future::{Future, ready};

use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::registry_reload::cleanup::ToolRoutingCleanup as _;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::registry_reload::ports::ServerRows;

struct OrderedRows(Vec<McpServerTable>);

impl ServerRows for OrderedRows {
    fn find_active(
        &self,
    ) -> impl Future<Output = Result<Vec<McpServerTable>, McpTableError>> + Send {
        ready(Ok(self.0.clone()))
    }
}

async fn reload_ordered(live: &McpRegistry, rows: Vec<McpServerTable>) {
    let ordered = OrderedRows(rows);
    let builder = live.builder();
    let mutator = live.mutator(&builder, &ordered);
    mutator.reload_and_prune_owners().await.unwrap();
}

fn aliased_row(id: &str, url: &str, spec: &str) -> McpServerTable {
    let mut row = server_row(url);
    row.server_id = id.to_owned();
    row.server_name = Some(id.to_owned());
    row.alias = Some("foo".to_owned());
    row.spec_path = Some(spec.to_owned());
    row
}

async fn failed_admin_refresh_keeps_handler() {
    let live = registry(&config());
    let mut tasks = JoinSet::new();
    let (url, _) = upstream(&mut tasks, "original").await;
    let dir = TempDir::new().unwrap();
    let spec = operation_spec(&dir, "read").await;
    let mut row = aliased_row("foo-id", &url, &spec);
    reload_ordered(&live, vec![row.clone()]).await;
    let original = live.tools.get_tool("foo-read").unwrap();

    fs::remove_file(spec).await.unwrap();
    row.instructions = Some("Read the latest entry".to_owned());
    assert_admin_spec_error(&live, &row).await;
    let retained = live.tools.get_tool("foo-read").unwrap();
    assert!(Arc::ptr_eq(&original.handler, &retained.handler));
    assert_routes(&live, "foo-id", "foo", "read").await;
    assert_eq!(invoke(&live, "foo-read").await, "original");

    row.auth_type = Some(MCPAuth::BearerToken);
    assert_admin_spec_error(&live, &row).await;
    assert_retired(&live, "foo", "read");
    tasks.shutdown().await;
}

async fn assert_admin_spec_error(live: &McpRegistry, row: &McpServerTable) {
    let error = live.update(row).await.unwrap_err();
    assert!(matches!(error, MutationError::Register(_)));
}

#[tokio::test]
async fn failed_update_retires_handler() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let (old, _) = upstream(&mut tasks, "original").await;
    let (new, _) = upstream(&mut tasks, "replacement").await;
    let dir = TempDir::new().unwrap();
    let spec = operation_spec(&dir, "read").await;
    live.add(&aliased_row("foo-id", &old, &spec)).await.unwrap();
    assert_routes(&live, "foo-id", "foo", "read").await;
    assert_eq!(invoke(&live, "foo-read").await, "original");

    let missing = format!("{new}/missing.json");
    let replacement = aliased_row("foo-id", &new, &missing);
    let error = live.update(&replacement).await.unwrap_err();
    assert!(matches!(error, MutationError::Register(_)));
    assert_eq!(
        error.to_string(),
        format!(
            "Failed to register OpenAPI tools for server foo: the OpenAPI spec at {missing} answered with status 404"
        )
    );
    assert_eq!(registered_urls(&live).await, [Some(new)]);
    assert_retired(&live, "foo", "read");
    tasks.shutdown().await;
}

async fn relabeled_db_claim_retires() {
    let live = registry(&config());
    let dir = TempDir::new().unwrap();
    let mut tasks = JoinSet::new();
    let (foo, _) = upstream(&mut tasks, "foo response").await;
    let (bar, _) = upstream(&mut tasks, "bar response").await;
    let read = operation_spec(&dir, "read").await;
    let first = aliased_row("foo-id", &foo, &read);
    let mut second = aliased_row("bar-id", &bar, &read);
    reload_ordered(&live, vec![first.clone(), second.clone()]).await;
    assert_routes(&live, "bar-id", "foo", "read").await;

    second.alias = Some("bar".to_owned());
    second.spec_path = Some(operation_spec(&dir, "foo-read").await);
    reload_ordered(&live, vec![second, first]).await;
    assert_routes(&live, "foo-id", "foo", "read").await;
    virtual_read(&live).await;
    assert_eq!(invoke(&live, "bar-foo-read").await, "bar response");
    tasks.shutdown().await;
}

async fn discover_archive_after_retirement(live: &McpRegistry) {
    let remote = serde_json::from_str(
        r#"{"archive":{"server_id":"archive-id","transport":"http","url":"https://archive.test"}}"#,
    )
    .unwrap();
    live.load_servers_from_config(&remote, None).await.unwrap();
    start_discovery(live, Arc::new(LocalLister(Arc::clone(&live.tools))));
    live.parts.tasks.close();
    live.parts.tasks.wait().await;
    assert_routes(live, "foo-id", "foo", "read").await;
    virtual_read(live).await;
}
