use betterlite_mcp::config_loader::error::ConfigError;

use super::error::McpRegistryError;

async fn delayed_config_spec(
    tasks: &mut JoinSet<()>,
    started: Arc<Notify>,
    resume: Arc<Notify>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/spec.json",
        get(move || async move {
            started.notify_one();
            resume.notified().await;
            r#"{"paths":{"/tool":{"get":{"operationId":"read"}}}}"#
        }),
    );
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}/spec.json")
}

async fn overlapping_configs(tasks: &mut JoinSet<()>, replacement_id: &str) -> McpRegistry {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let dir = TempDir::new().unwrap();
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let slow = delayed_config_spec(tasks, Arc::clone(&started), Arc::clone(&resume)).await;
    let fast = operation_spec(&dir, "write").await;
    let (reader, _) = upstream(tasks, "reader").await;
    let (writer, _) = upstream(tasks, "writer").await;
    let first = serde_json::from_str(&format!(
        r#"{{"reader":{{"server_id":"reader-id","alias":"shared","transport":"http","url":"{reader}","spec_path":"{slow}"}}}}"#
    )).unwrap();
    let second = serde_json::from_str(&format!(
        r#"{{"writer":{{"server_id":"{replacement_id}","alias":"shared","transport":"http","url":"{writer}","spec_path":"{fast}"}}}}"#
    )).unwrap();
    let next = async {
        started.notified().await;
        assert_server_name(&live, "reader-id", "shared").await;
        live.load_servers_from_config(&second, None).await.unwrap();
        assert_routes(&live, replacement_id, "shared", "write").await;
        assert_eq!(invoke(&live, "shared-write").await, "writer");
        assert!(live.tools.get_tool("shared-read").is_none());
        resume.notify_one();
    };
    let (result, ()) = Box::pin(timeout(Duration::from_secs(10), async {
        tokio::join!(live.load_servers_from_config(&first, None), next)
    }))
    .await
    .unwrap();
    result.unwrap();
    assert_routes(&live, replacement_id, "shared", "write").await;
    assert_eq!(invoke(&live, "shared-write").await, "writer");
    live
}

#[tokio::test]
async fn overlapping_loads_keep_tools() {
    let mut tasks = JoinSet::new();
    let live = overlapping_configs(&mut tasks, "writer-id").await;
    assert_routes(&live, "reader-id", "shared", "read").await;
    assert_eq!(invoke(&live, "shared-read").await, "reader");
    tasks.shutdown().await;
}

#[tokio::test]
async fn newer_config_definition_wins() {
    let mut tasks = JoinSet::new();
    let live = overlapping_configs(&mut tasks, "reader-id").await;
    assert_retired(&live, "shared", "read");
    tasks.shutdown().await;
}

#[tokio::test]
async fn exact_operation_precedes_bare() {
    let live = registry(&config());
    let dir = TempDir::new().unwrap();
    let spec = dir.path().join("operations.json");
    fs::write(
        &spec,
        r#"{"paths":{"/first":{"get":{"operationId":"read"}},"/second":{"get":{"operationId":"foo-read"}}}}"#,
    )
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/first", get(|| async { "foo response" }))
        .route("/second", get(|| async { "different operation" }));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let path = spec.to_str().unwrap();
    let config_file = serde_json::from_str(&format!(
        r#"{{"foo":{{"server_id":"foo-id","transport":"http","url":"http://{address}","spec_path":"{path}"}}}}"#
    )).unwrap();
    live.load_servers_from_config(&config_file, None)
        .await
        .unwrap();
    assert_routes(&live, "foo-id", "foo", "read").await;
    virtual_read(&live).await;
    assert_eq!(invoke(&live, "foo-foo-read").await, "different operation");
    tasks.shutdown().await;
}

#[tokio::test]
async fn later_error_keeps_owned_tools() {
    let live = registry(&config());
    let mut existing = server_row("https://database.test/mcp");
    existing.server_id = "id".to_owned();
    live.add(&existing).await.unwrap();
    let dir = TempDir::new().unwrap();
    let read = operation_spec(&dir, "read").await;
    let servers = serde_json::from_str(&format!(r#"{{
        "docs":{{"server_id":"reader","transport":"http","url":"https://docs.test","spec_path":"{read}"}},
        "other":{{"server_id":"id","transport":"http","url":"https://config.test"}}
    }}"#)).unwrap();
    let error = live
        .load_servers_from_config(&servers, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::CollisionDatabase { server_id, .. }) if server_id == "id"
    ));
    assert!(live.tools.get_tool("docs-read").is_some());
    assert_routes(&live, "reader", "docs", "read").await;
}
