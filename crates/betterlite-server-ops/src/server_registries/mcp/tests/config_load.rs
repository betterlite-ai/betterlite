use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::config_loader::error::ConfigError;
use betterlite_mcp::server_utils::prefixes::compute_short_server_prefix;
use futures_util::FutureExt as _;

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

async fn run_overlapping<F>(live: &McpRegistry, servers: &JsonValue, concurrent: F)
where
    F: Future<Output = ()>,
{
    let (result, ()) = Box::pin(timeout(Duration::from_secs(10), async {
        tokio::join!(live.load_servers_from_config(servers, None), concurrent)
    }))
    .await
    .unwrap();
    result.unwrap();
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
        live.load_servers_from_config(&second, None).await.unwrap();
        assert_routes(&live, replacement_id, "shared", "write").await;
        assert_eq!(invoke(&live, "shared-write").await, "writer");
        assert!(live.tools.get_tool("shared-read").is_none());
        resume.notify_one();
    };
    run_overlapping(&live, &first, next).await;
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
async fn config_waits_for_publication() {
    let (database, live) = db_registry().await;
    let dir = TempDir::new().unwrap();
    let read = operation_spec(&dir, "read").await;
    let write = operation_spec(&dir, "write").await;
    insert_server(&database, "writer", "db", "https://db.test", &write).await;
    let servers = serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"reader","transport":"http","url":"https://docs.test","spec_path":"{read}"}}}}"#
    )).unwrap();
    let staged = live.stage_config(&servers, None).await.unwrap();
    let snapshot = Arc::clone(&staged.servers);
    let writer = live.servers.write().await;
    let mut publishing = Box::pin(live.publish_config(staged));
    assert!(publishing.as_mut().now_or_never().is_none());
    drop(snapshot.try_write().unwrap());
    assert!(live.tools.get_tool("docs-read").is_none());
    drop(writer);
    publishing.await.unwrap();
    assert!(live.tools.get_tool("docs-read").is_some());
    assert_routes(&live, "reader", "docs", "read").await;
    live.reload_servers_from_database().await.unwrap();
    assert_routes(&live, "reader", "docs", "read").await;
    assert_routes(&live, "writer", "db", "write").await;
    database.close().await.unwrap();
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

fn docs_config(alias: &str, url: &str, path: &str) -> JsonValue {
    serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"id","alias":"{alias}","transport":"http","url":"{url}","spec_path":"{path}"}}}}"#
    )).unwrap()
}

#[tokio::test]
async fn config_publishes_matched_pair() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let spec = operation_spec(&dir, "write").await;
    let (old_url, calls) = upstream(&mut tasks, "original").await;
    let (new_url, _) = upstream(&mut tasks, "replacement").await;
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let pending = delayed_config_spec(&mut tasks, Arc::clone(&started), Arc::clone(&resume)).await;
    let initial = docs_config("old", &old_url, &spec);
    live.load_servers_from_config(&initial, None).await.unwrap();
    let replacement = docs_config("new", &new_url, &pending);
    let unrelated = async {
        started.notified().await;
        let other =
            serde_json::from_str(r#"{"other":{"transport":"http","url":"https://other.test"}}"#)
                .unwrap();
        live.load_servers_from_config(&other, None).await.unwrap();
        assert_routes(&live, "id", "old", "write").await;
        let urls = registered_urls(&live).await;
        assert!(urls.contains(&Some(old_url)));
        assert!(!urls.contains(&Some(new_url)));
        assert_eq!(invoke(&live, "old-write").await, "original");
        resume.notify_one();
    };
    run_overlapping(&live, &replacement, unrelated).await;
    assert_retired(&live, "old", "write");
    assert_eq!(registered_urls(&live).await.len(), 2);
    assert_routes(&live, "id", "new", "read").await;
    assert_eq!(invoke(&live, "new-read").await, "replacement");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
}

#[tokio::test]
async fn reversed_config_publications() {
    let live = registry(&config());
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let path = operation_spec(&dir, "read").await;
    let (old, old_calls) = upstream(&mut tasks, "old").await;
    let (new, _) = upstream(&mut tasks, "new").await;
    let first = live
        .stage_config(&docs_config("docs", &old, &path), None)
        .await
        .unwrap();
    let second = live
        .stage_config(&docs_config("docs", &new, &path), None)
        .await
        .unwrap();
    assert!(registered_urls(&live).await.is_empty());
    live.publish_config(second).await.unwrap();
    live.publish_config(first).await.unwrap();
    assert_eq!(registered_urls(&live).await, [Some(new)]);
    assert_routes(&live, "id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "new");
    assert_eq!(old_calls.load(Ordering::SeqCst), 0);
    tasks.shutdown().await;
}

#[tokio::test]
async fn config_snapshot_keeps_db_ids() {
    let live = registry(&config());
    let mut existing = server_row("https://database.test/mcp");
    existing.server_id = "id".to_owned();
    live.add(&existing).await.unwrap();
    let definition = docs_config("docs", "https://config.test", "");
    let error = live
        .load_servers_from_config(&definition, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::CollisionDatabase { server_id, .. }) if server_id == "id"
    ));
    assert_eq!(
        registered_urls(&live).await,
        [Some("https://database.test/mcp".to_owned())]
    );
    assert!(live.config_servers.read().unwrap().is_empty());
}

#[tokio::test]
async fn overlapping_short_prefixes() {
    let mut live = registry(&config());
    live.prefixes.short_prefix_enabled = true;
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let local = operation_spec(&dir, "read").await;
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let pending = delayed_config_spec(&mut tasks, Arc::clone(&started), Arc::clone(&resume)).await;
    let (slow, _) = upstream(&mut tasks, "slow").await;
    let (fast, _) = upstream(&mut tasks, "fast").await;
    let natural = compute_short_server_prefix("config-2", 0).unwrap();
    assert_eq!(
        compute_short_server_prefix("config-129", 0).unwrap(),
        natural
    );
    let next = compute_short_server_prefix("config-129", 1).unwrap();
    let first = serde_json::from_str(&format!(
        r#"{{"slow":{{"server_id":"config-129","transport":"http","url":"{slow}","spec_path":"{pending}"}}}}"#
    )).unwrap();
    let second = serde_json::from_str(&format!(
        r#"{{"fast":{{"server_id":"config-2","transport":"http","url":"{fast}","spec_path":"{local}"}}}}"#
    )).unwrap();
    let concurrent = async {
        started.notified().await;
        live.load_servers_from_config(&second, None).await.unwrap();
        assert_routes(&live, "config-2", &natural, "read").await;
        resume.notify_one();
    };
    run_overlapping(&live, &first, concurrent).await;
    assert_routes(&live, "config-129", &next, "read").await;
    let fast_name = format!("{natural}-read");
    assert_eq!(live.owners.read().unwrap().mapping[&fast_name], natural);
    assert_eq!(invoke(&live, &fast_name).await, "fast");
    assert_eq!(invoke(&live, &format!("{next}-read")).await, "slow");
    tasks.shutdown().await;
}

#[tokio::test]
async fn deferred_discovery_on_publish() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let started = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let pending = delayed_config_spec(&mut tasks, Arc::clone(&started), Arc::clone(&resume)).await;
    let (url, _) = upstream(&mut tasks, "replacement").await;
    let initial = docs_config("old", "https://old.test", "");
    live.load_servers_from_config(&initial, None).await.unwrap();
    let replacement = serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"id","transport":"http","url":"{url}","spec_path":"{pending}","auth_type":"oauth2","oauth2_flow":"authorization_code"}}}}"#
    )).unwrap();
    let unrelated = async {
        started.notified().await;
        assert!(!live.slots.slot_exists("id"));
        let other =
            serde_json::from_str(r#"{"other":{"transport":"http","url":"https://other.test"}}"#)
                .unwrap();
        live.load_servers_from_config(&other, None).await.unwrap();
        live.parts.tasks.close();
        live.parts.tasks.wait().await;
        live.parts.tasks.reopen();
        assert!(!live.slots.slot_exists("id"));
        resume.notify_one();
    };
    run_overlapping(&live, &replacement, unrelated).await;
    assert!(live.slots.slot_exists("id"));
    assert_routes(&live, "id", "docs", "read").await;
    live.parts.tasks.close();
    live.parts.tasks.wait().await;
    assert!(live.slots.slot_exists("id"));
    let held = live.servers.read().await;
    let server = held.server_by_id("id", None).unwrap();
    let attempt = live.slots.prime_one(server).unwrap();
    assert!(attempt.borrow().is_some());
    drop(held);
    tasks.shutdown().await;
}
