use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_mcp::registry_reload::RegistryMutator;
use betterlite_mcp::registry_reload::cleanup::ToolRoutingCleanup as _;
use betterlite_mcp::registry_reload::ports::ServerRows;

struct OrderedRows(Vec<McpServerTable>);

impl ServerRows for OrderedRows {
    async fn find_active(&self) -> Result<Vec<McpServerTable>, McpTableError> {
        Ok(self.0.clone())
    }
}

async fn reload_ordered(live: &McpRegistry, rows: Vec<McpServerTable>) {
    let ordered = OrderedRows(rows);
    let builder = live.builder();
    let mutator = RegistryMutator {
        rows: &ordered,
        ..live.mutator(&builder)
    };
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
