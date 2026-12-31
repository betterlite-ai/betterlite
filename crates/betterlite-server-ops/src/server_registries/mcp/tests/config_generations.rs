use std::pin::Pin;
use std::sync::Mutex;

use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod;
use betterlite_mcp::registry_reload::cleanup::server_names;
use deadpool_postgres::Pool;
use secrecy::ExposeSecret as _;

use super::{ConfigBatch, ConfigLoad};

#[tokio::test]
async fn config_publishes_each_spec() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let (database_url, _) = upstream(&mut tasks, "database").await;
    let (config_url, _) = upstream(&mut tasks, "config").await;
    let mut row = server_row(&database_url);
    row.alias = Some("docs".to_owned());
    row.spec_path = Some(operation_spec(&dir, "read").await);
    live.add(&row).await.unwrap();
    let first = delayed_document(&mut tasks, Document::Search).await;
    let second = delayed_document(&mut tasks, Document::OpenApi).await;
    let (search, archive) = (&first.url, &second.url);
    let servers = serde_json::from_str(&format!(r#"{{
        "docs":{{"server_id":"config-id","transport":"http","url":"{config_url}","spec_path":"{search}"}},
        "archive":{{"server_id":"archive-id","transport":"http","url":"https://archive.test","spec_path":"{archive}"}}
    }}"#)).unwrap();
    let paused = async {
        first.started.notified().await;
        assert!(
            live.servers
                .read()
                .await
                .is_config_declared_server("config-id")
        );
        assert_routes(&live, "github-id", "docs", "read").await;
        assert_eq!(invoke(&live, "docs-read").await, "database");
        first.resume.notify_one();
        second.started.notified().await;
        assert_routes(&live, "config-id", "docs", "search").await;
        assert_eq!(invoke(&live, "docs-search").await, "config");
        second.resume.notify_one();
    };
    run_overlapping(&live, &servers, paused).await.unwrap();
    let owner = owner_id(&live, "docs-read").await;
    assert_eq!(owner_id(&live, "read").await, owner);
    let served = if owner == "github-id" {
        "database"
    } else {
        "config"
    };
    assert_eq!(invoke(&live, "docs-read").await, served);
    tasks.shutdown().await;
}

#[tokio::test]
async fn config_generation_guards_tools() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let path = operation_spec(&dir, "read").await;
    let (old, old_calls) = upstream(&mut tasks, "old").await;
    let (new, _) = upstream(&mut tasks, "new").await;
    let initial = docs_config("docs", &old, &path);
    live.load_servers_from_config(&initial, None).await.unwrap();
    let before_write = snapshot(&live).await;
    let older = Arc::clone(&live.parts.sink.latest.lock().unwrap()["id"]);
    let registrations = &live.parts.sink.registrations;
    let staged = registrations.lock().unwrap().configured["id"].clone();
    let stale_publish = |held: &ServerRegistry| {
        let batch = ConfigBatch {
            origins: Vec::new().into_iter(),
            staged: vec![("id".to_owned(), staged.clone(), Arc::clone(&older))],
            accepted: Vec::new(),
        };
        let load = ConfigLoad {
            live: &live,
            batch: Mutex::new(batch),
        };
        load.publish(Some(server_names(held, &live.prefixes)), true);
    };
    let pending = delayed_document(&mut tasks, Document::OpenApi).await;
    let replacement = docs_config("docs", &new, &pending.url);
    let racing = async {
        pending.started.notified().await;
        // The older load still finds its own URL installed, as it would before the replacement's write.
        stale_publish(&before_write);
        assert_eq!(registered_urls(&live).await, [Some(new.clone())]);
        assert_retired(&live, "docs", "read");
        stale_publish(&*live.servers.read().await);
        assert!(live.tools.get_tool("docs-read").is_none());
        assert_retired(&live, "docs", "read");
        pending.resume.notify_one();
    };
    run_overlapping(&live, &replacement, racing).await.unwrap();
    assert_routes(&live, "id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "new");
    assert_eq!(old_calls.load(Ordering::SeqCst), 0);
    tasks.shutdown().await;
}

async fn exhaust(pool: &Pool) -> Vec<deadpool_postgres::Object> {
    let mut held = Vec::new();
    while held.len() < pool.status().max_size {
        held.push(pool.get().await.unwrap());
    }
    held
}

// Drives the load until its stored-client lookup joins the waiters for a pooled connection.
async fn until_lookup<F>(mut load: Pin<&mut F>, pool: &Pool, waiters: usize)
where
    F: Future,
{
    poll_fn(|context| {
        assert!(load.as_mut().poll(context).is_pending());
        if pool.status().waiting < waiters {
            return Poll::Pending;
        }
        Poll::Ready(())
    })
    .await;
}

// Drives the work until the signal fires, so a delayed document has its request.
async fn until_notified<F>(mut work: Pin<&mut F>, signal: &Notify)
where
    F: Future,
{
    let mut fired = Box::pin(signal.notified());
    poll_fn(|context| {
        assert!(work.as_mut().poll(context).is_pending());
        fired.as_mut().poll(context)
    })
    .await;
}

fn secret(server: &MCPServer) -> &str {
    let stored = server.fields.client_secret.as_ref().unwrap();
    stored.0.0.expose_secret()
}

#[tokio::test]
async fn dcr_respects_replacement() {
    let (database, mut live) = db_registry().await;
    live.parts.spec_fetcher.validation = false;
    let seed = r#"INSERT INTO "LiteLLM_MCPServerOAuthClient" (server_id, credentials)
        VALUES ('id', '{"client_id":"persisted","client_secret":"stored","token_endpoint_auth_method":"client_secret_post"}')"#;
    database.execute(seed, &[]).await.unwrap();
    let pool = database.store().pool.clone().unwrap();
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let (old, old_calls) = upstream(&mut tasks, "old").await;
    let (new, _) = upstream(&mut tasks, "new").await;
    let read = operation_spec(&dir, "read").await;
    let write = operation_spec(&dir, "write").await;
    let first = oauth_config(&old, &read);
    let replacement = serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"id","transport":"http","url":"{new}","spec_path":"{write}","auth_type":"oauth2","oauth2_flow":"authorization_code","client_id":"explicit","client_secret":"explicit-secret"}}}}"#
    )).unwrap();
    let connections = exhaust(&pool).await;
    let mut older = Box::pin(live.load_servers_from_config(&first, None));
    until_lookup(older.as_mut(), &pool, 1).await;
    live.load_servers_from_config(&replacement, None)
        .await
        .unwrap();
    drop(connections);
    older.await.unwrap();
    let current = snapshot(&live).await;
    let server = current.server_by_id("id", None).unwrap();
    assert_eq!(server.fields.url.as_deref(), Some(new.as_str()));
    assert_eq!(server.fields.client_id.as_deref(), Some("explicit"));
    assert_eq!(secret(server), "explicit-secret");
    assert_routes(&live, "id", "docs", "write").await;
    assert_eq!(invoke(&live, "docs-write").await, "new");
    assert_retired(&live, "docs", "read");
    assert_eq!(old_calls.load(Ordering::SeqCst), 0);
    hydrate_beside_discovery(&live, &pool, &mut tasks).await;
    tasks.shutdown().await;
    database.close().await.unwrap();
}

async fn hydrate_beside_discovery(live: &McpRegistry, pool: &Pool, tasks: &mut JoinSet<()>) {
    let provider = delayed_document(tasks, Document::OAuth).await;
    let matching = oauth_config(&provider.url, "");
    let connections = exhaust(pool).await;
    let mut load = Box::pin(live.load_servers_from_config(&matching, None));
    until_lookup(load.as_mut(), pool, 1).await;
    // Discovery writes the endpoints into the same registration while the stored client is read.
    let installed = snapshot(live).await;
    let registered = installed.server_by_id("id", None).unwrap();
    drop(live.slots.prime_one(registered).unwrap());
    provider.started.notified().await;
    provider.resume.notify_one();
    drain(live).await;
    drop(connections);
    load.await.unwrap();
    let current = snapshot(live).await;
    let server = current.server_by_id("id", None).unwrap();
    let base = &provider.url;
    assert_eq!(
        server.fields.authorization_url,
        Some(format!("{base}/authorize"))
    );
    assert_eq!(server.fields.client_id.as_deref(), Some("persisted"));
    assert_eq!(secret(server), "stored");
    assert_eq!(
        server.fields.token_endpoint_auth_method,
        Some(MCPTokenEndpointAuthMethod::ClientSecretPost)
    );
}

#[tokio::test]
async fn identical_reload_keeps_rotated_client() {
    let (database, live) = db_registry().await;
    let seed = r#"INSERT INTO "LiteLLM_MCPServerOAuthClient" (server_id, credentials)
        VALUES ('id', '{"client_id":"persisted"}')"#;
    database.execute(seed, &[]).await.unwrap();
    let pool = database.store().pool.clone().unwrap();
    let definition = docs_config("docs", "https://docs.test", "");
    let connections = exhaust(&pool).await;
    let mut older = Box::pin(live.load_servers_from_config(&definition, None));
    until_lookup(older.as_mut(), &pool, 1).await;
    let mut newer = Box::pin(live.load_servers_from_config(&definition, None));
    until_lookup(newer.as_mut(), &pool, 2).await;
    let mut held = connections.into_iter();
    // The pool hands connections out in arrival order, so the older lookup reads first.
    drop(held.next());
    older.await.unwrap();
    let rotate = r#"UPDATE "LiteLLM_MCPServerOAuthClient"
        SET credentials = '{"client_id":"rotated"}' WHERE server_id = 'id'"#;
    let writer = held.next().unwrap();
    writer.execute(rotate, &[]).await.unwrap();
    drop(writer);
    drop(held);
    newer.await.unwrap();
    let current = snapshot(&live).await;
    let server = current.server_by_id("id", None).unwrap();
    assert_eq!(server.fields.client_id.as_deref(), Some("rotated"));
    database.close().await.unwrap();
}

#[tokio::test]
async fn spec_live_during_dcr_lookup() {
    let (database, live) = db_registry().await;
    let pool = database.store().pool.clone().unwrap();
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let (docs, _) = upstream(&mut tasks, "docs").await;
    let servers = docs_config("docs", &docs, &operation_spec(&dir, "read").await);
    let connections = exhaust(&pool).await;
    let mut load = Box::pin(live.load_servers_from_config(&servers, None));
    until_lookup(load.as_mut(), &pool, 1).await;
    assert_routes(&live, "id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "docs");
    drop(connections);
    load.await.unwrap();
    assert_routes(&live, "id", "docs", "read").await;
    tasks.shutdown().await;
    database.close().await.unwrap();
}

#[tokio::test]
async fn spec_live_during_next_oauth_fetch() {
    let environment = BTreeMap::from([(ON_STARTUP_VARIABLE.to_owned(), "true".to_owned())]);
    let live = McpRegistry::new(McpRegistryInputs {
        config: &config(),
        db: None,
        http: client(),
        environment: &environment,
        tasks: TaskTracker::new(),
    })
    .unwrap();
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let (writer, _) = upstream(&mut tasks, "writer").await;
    let write = operation_spec(&dir, "write").await;
    let provider = delayed_document(&mut tasks, Document::OAuth).await;
    let base = &provider.url;
    let servers = serde_json::from_str(&format!(r#"{{
        "archive":{{"server_id":"writer","transport":"http","url":"{writer}","spec_path":"{write}"}},
        "docs":{{"server_id":"id","transport":"http","url":"{base}","auth_type":"oauth2","oauth2_flow":"authorization_code"}}
    }}"#)).unwrap();
    let fetching = async {
        provider.started.notified().await;
        assert!(!live.servers.read().await.is_config_declared_server("id"));
        assert_routes(&live, "writer", "archive", "write").await;
        assert_eq!(invoke(&live, "archive-write").await, "writer");
        provider.resume.notify_one();
    };
    run_overlapping(&live, &servers, fetching).await.unwrap();
    assert_routes(&live, "writer", "archive", "write").await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn refresh_drops_removed_operation() {
    let (database, live) = db_registry().await;
    let pool = database.store().pool.clone().unwrap();
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let (docs, _) = upstream(&mut tasks, "docs").await;
    let file = dir.path().join("docs.json");
    let both =
        r#"{"paths":{"/tool":{"get":{"operationId":"read"},"post":{"operationId":"search"}}}}"#;
    fs::write(&file, both).await.unwrap();
    let servers = docs_config("docs", &docs, file.to_str().unwrap());
    live.load_servers_from_config(&servers, None).await.unwrap();
    assert_routes(&live, "id", "docs", "search").await;
    let read = r#"{"paths":{"/tool":{"get":{"operationId":"read"}}}}"#;
    fs::write(&file, read).await.unwrap();
    let connections = exhaust(&pool).await;
    let mut refresh = Box::pin(live.load_servers_from_config(&servers, None));
    until_lookup(refresh.as_mut(), &pool, 1).await;
    assert_retired(&live, "docs", "search");
    assert_routes(&live, "id", "docs", "read").await;
    drop(connections);
    refresh.await.unwrap();
    assert_retired(&live, "docs", "search");
    tasks.shutdown().await;
    database.close().await.unwrap();
}

#[tokio::test]
async fn refresh_to_no_operations_retires_spec() {
    let (database, live) = db_registry().await;
    let pool = database.store().pool.clone().unwrap();
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let (docs, _) = upstream(&mut tasks, "docs").await;
    let file = dir.path().join("docs.json");
    fs::write(
        &file,
        r#"{"paths":{"/tool":{"get":{"operationId":"read"}}}}"#,
    )
    .await
    .unwrap();
    let servers = docs_config("docs", &docs, file.to_str().unwrap());
    live.load_servers_from_config(&servers, None).await.unwrap();
    assert_routes(&live, "id", "docs", "read").await;
    fs::write(&file, r#"{"paths":{}}"#).await.unwrap();
    let connections = exhaust(&pool).await;
    let mut refresh = Box::pin(live.load_servers_from_config(&servers, None));
    until_lookup(refresh.as_mut(), &pool, 1).await;
    assert_retired(&live, "docs", "read");
    drop(connections);
    refresh.await.unwrap();
    assert_retired(&live, "docs", "read");
    tasks.shutdown().await;
    database.close().await.unwrap();
}

#[tokio::test]
async fn database_add_hides_config_spec() {
    let (database, mut live) = db_registry().await;
    live.parts.spec_fetcher.validation = false;
    let pool = database.store().pool.clone().unwrap();
    let mut tasks = JoinSet::new();
    let (configured, config_calls) = upstream(&mut tasks, "config").await;
    let (stored, _) = upstream(&mut tasks, "database").await;
    let config_spec = delayed_document(&mut tasks, Document::OpenApi).await;
    let row_spec = delayed_document(&mut tasks, Document::OpenApi).await;
    let servers = docs_config("docs", &configured, &config_spec.url);
    let mut row = server_row(&stored);
    row.server_id = "id".to_owned();
    row.alias = Some("docs".to_owned());
    row.spec_path = Some(row_spec.url.clone());
    let connections = exhaust(&pool).await;
    let mut load = Box::pin(live.load_servers_from_config(&servers, None));
    until_notified(load.as_mut(), &config_spec.started).await;
    let mut add = Box::pin(live.add(&row));
    until_notified(add.as_mut(), &row_spec.started).await;
    config_spec.resume.notify_one();
    until_lookup(load.as_mut(), &pool, 1).await;
    // Lookup already picks the row, so the configured handler must not answer either spelling.
    assert_retired(&live, "docs", "read");
    drop(connections);
    load.await.unwrap();
    assert_retired(&live, "docs", "read");
    row_spec.resume.notify_one();
    add.await.unwrap();
    assert_routes(&live, "id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "database");
    assert_eq!(config_calls.load(Ordering::SeqCst), 0);
    tasks.shutdown().await;
    database.close().await.unwrap();
}

#[tokio::test]
async fn update_claims_pending_alias() {
    let (database, mut live) = db_registry().await;
    live.parts.spec_fetcher.validation = false;
    let pool = database.store().pool.clone().unwrap();
    let mut tasks = JoinSet::new();
    let (configured, _) = upstream(&mut tasks, "config").await;
    let (stored, _) = upstream(&mut tasks, "database").await;
    let earlier = json!({"archive":{"server_id":"github-id","transport":"http","url":"https://archive.test"}});
    live.load_servers_from_config(&earlier, None).await.unwrap();
    let dir = TempDir::new().unwrap();
    let mut row = aliased_row("github-id", &stored, &operation_spec(&dir, "old").await);
    live.add(&row).await.unwrap();
    assert_routes(&live, "github-id", "foo", "old").await;
    let config_spec = delayed_document(&mut tasks, Document::Search).await;
    let row_spec = delayed_document(&mut tasks, Document::OpenApi).await;
    let servers = docs_config("docs", &configured, &config_spec.url);
    let connections = exhaust(&pool).await;
    let mut load = Box::pin(live.load_servers_from_config(&servers, None));
    until_notified(load.as_mut(), &config_spec.started).await;
    row.alias = Some("docs".to_owned());
    row.spec_path = Some(row_spec.url.clone());
    let mut update = Box::pin(live.update(&row));
    until_notified(update.as_mut(), &row_spec.started).await;
    assert_server_name(&live, "github-id", "docs").await;
    config_spec.resume.notify_one();
    until_lookup(load.as_mut(), &pool, 1).await;
    assert_routes(&live, "id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "config");
    assert_retired(&live, "foo", "old");
    row_spec.resume.notify_one();
    update.await.unwrap();
    assert_routes(&live, "github-id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "database");
    assert_routes(&live, "id", "docs", "search").await;
    assert_eq!(invoke(&live, "docs-search").await, "config");
    drop(connections);
    load.await.unwrap();
    tasks.shutdown().await;
    database.close().await.unwrap();
}

// Answers each request with the next body and holds the second one, the refresh under test, until resume fires.
async fn sequenced_spec(tasks: &mut JoinSet<()>, bodies: [&'static str; 3]) -> PendingDocument {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pending = PendingDocument {
        url: format!("http://{}/spec.json", listener.local_addr().unwrap()),
        started: Arc::new(Notify::new()),
        resume: Arc::new(Notify::new()),
    };
    let started = Arc::clone(&pending.started);
    let resume = Arc::clone(&pending.resume);
    let served = Arc::new(AtomicUsize::new(0));
    let reply = get(move || async move {
        let index = served.fetch_add(1, Ordering::SeqCst);
        if index == 1 {
            started.notify_one();
            resume.notified().await;
        }
        bodies.get(index).copied().unwrap_or_default().to_owned()
    });
    let app = Router::new().route("/spec.json", reply);
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    pending
}

#[tokio::test]
async fn failed_identical_load_keeps_spec() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let (docs, _) = upstream(&mut tasks, "docs").await;
    let both =
        r#"{"paths":{"/tool":{"get":{"operationId":"read"},"post":{"operationId":"search"}}}}"#;
    let spec = sequenced_spec(&mut tasks, [both, both, "not json"]).await;
    let servers = docs_config("docs", &docs, &spec.url);
    live.load_servers_from_config(&servers, None).await.unwrap();
    let interrupting = async {
        spec.started.notified().await;
        let error = live
            .load_servers_from_config(&servers, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            McpRegistryError::Config(ConfigError::OpenApi { .. })
        ));
        assert_routes(&live, "id", "docs", "search").await;
        spec.resume.notify_one();
    };
    run_overlapping(&live, &servers, interrupting)
        .await
        .unwrap();
    assert_routes(&live, "id", "docs", "read").await;
    assert_routes(&live, "id", "docs", "search").await;
    assert_eq!(invoke(&live, "docs-read").await, "docs");
    assert_eq!(invoke(&live, "docs-search").await, "docs");
    tasks.shutdown().await;
}
