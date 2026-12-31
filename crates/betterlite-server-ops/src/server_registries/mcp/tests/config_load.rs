use std::future::poll_fn;
use std::sync::atomic::AtomicBool;
use std::task::Poll;

use axum::routing::MethodRouter;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::config_loader::error::ConfigError;
use betterlite_mcp::discovery_slots::settings::ON_STARTUP_VARIABLE;
use betterlite_mcp::server_utils::prefixes::compute_short_server_prefix;
use futures_util::FutureExt as _;

use super::error::McpRegistryError;

#[derive(Clone, Copy)]
enum Document {
    OpenApi,
    Search,
    RefreshedSpec,
    OAuth,
}

struct PendingDocument {
    url: String,
    started: Arc<Notify>,
    resume: Arc<Notify>,
}

impl PendingDocument {
    fn delayed_reply(&self, body: String, refresh: Option<&'static str>) -> MethodRouter {
        let started = Arc::clone(&self.started);
        let resume = Arc::clone(&self.resume);
        let requested = Arc::new(AtomicBool::new(false));
        get(move || async move {
            if let Some(updated) = refresh
                && requested.swap(true, Ordering::SeqCst)
            {
                return updated.to_owned();
            }
            started.notify_one();
            resume.notified().await;
            body
        })
    }

    fn oauth_routes(&self) -> Router {
        let base = &self.url;
        let resource = format!(r#"{{"authorization_servers":["{base}"]}}"#);
        let endpoints = format!(
            r#"{{"authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token"}}"#
        );
        Router::new()
            .route("/", get(|| async { "ok" }))
            .route("/tool", get(|| async { "new" }))
            .route(
                "/.well-known/oauth-protected-resource",
                get(move || async move { resource }),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                self.delayed_reply(endpoints, None),
            )
    }
}

async fn delayed_document(tasks: &mut JoinSet<()>, kind: Document) -> PendingDocument {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut pending = PendingDocument {
        url: format!("http://{}", listener.local_addr().unwrap()),
        started: Arc::new(Notify::new()),
        resume: Arc::new(Notify::new()),
    };
    let app = match kind {
        Document::OpenApi | Document::Search | Document::RefreshedSpec => {
            let path = "/spec.json";
            pending.url.push_str(path);
            let spec = if matches!(kind, Document::Search) {
                r#"{"paths":{"/tool":{"get":{"operationId":"read"},"post":{"operationId":"search"}}}}"#
            } else {
                r#"{"paths":{"/tool":{"get":{"operationId":"read"}}}}"#
            };
            let refresh = matches!(kind, Document::RefreshedSpec)
                .then_some(r#"{"paths":{"/tool":{"get":{"operationId":"write"}}}}"#);
            Router::new().route(path, pending.delayed_reply(spec.to_owned(), refresh))
        }
        Document::OAuth => pending.oauth_routes(),
    };
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    pending
}

async fn run_overlapping<F>(
    live: &McpRegistry,
    servers: &JsonValue,
    concurrent: F,
) -> Result<(), McpRegistryError>
where
    F: Future<Output = ()>,
{
    let (result, ()) = Box::pin(timeout(Duration::from_secs(10), async {
        tokio::join!(live.load_servers_from_config(servers, None), concurrent)
    }))
    .await
    .unwrap();
    result
}

async fn overlapping_configs(tasks: &mut JoinSet<()>, replacement_id: &str) -> McpRegistry {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let dir = TempDir::new().unwrap();
    let pending = delayed_document(tasks, Document::OpenApi).await;
    let slow = &pending.url;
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
        pending.started.notified().await;
        assert_server_name(&live, "reader-id", "shared").await;
        live.load_servers_from_config(&second, None).await.unwrap();
        assert_routes(&live, replacement_id, "shared", "write").await;
        assert_eq!(invoke(&live, "shared-write").await, "writer");
        assert!(live.tools.get_tool("shared-read").is_none());
        pending.resume.notify_one();
    };
    run_overlapping(&live, &first, next).await.unwrap();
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
async fn overlapping_short_prefixes() {
    let mut live = registry(&config());
    live.prefixes.short_prefix_enabled = true;
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let local = operation_spec(&dir, "read").await;
    let spec = delayed_document(&mut tasks, Document::OpenApi).await;
    let pending = &spec.url;
    let (slow, _) = upstream(&mut tasks, "slow").await;
    let (fast, _) = upstream(&mut tasks, "fast").await;
    let natural = compute_short_server_prefix("config-2", 0).unwrap();
    assert_eq!(
        compute_short_server_prefix("config-129", 0).unwrap(),
        natural
    );
    let next = compute_short_server_prefix("config-129", 1).unwrap();
    let first = serde_json::from_str(&format!(
        r#"{{"slow":{{"server_id":"config-2","transport":"http","url":"{slow}","spec_path":"{pending}"}}}}"#
    )).unwrap();
    let second = serde_json::from_str(&format!(
        r#"{{"fast":{{"server_id":"config-129","transport":"http","url":"{fast}","spec_path":"{local}"}}}}"#
    )).unwrap();
    let concurrent = async {
        spec.started.notified().await;
        live.load_servers_from_config(&second, None).await.unwrap();
        assert_routes(&live, "config-129", &next, "read").await;
        spec.resume.notify_one();
    };
    run_overlapping(&live, &first, concurrent).await.unwrap();
    assert_routes(&live, "config-2", &natural, "read").await;
    let fast_name = format!("{next}-read");
    assert_eq!(live.owners.read().unwrap().mapping[&fast_name], next);
    assert_eq!(invoke(&live, &fast_name).await, "fast");
    assert_eq!(invoke(&live, &format!("{natural}-read")).await, "slow");
    tasks.shutdown().await;
}

fn docs_config(alias: &str, url: &str, path: &str) -> JsonValue {
    serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"id","alias":"{alias}","transport":"http","url":"{url}","spec_path":"{path}"}}}}"#
    )).unwrap()
}

#[tokio::test]
async fn newer_spec_at_same_url_wins() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let spec = delayed_document(&mut tasks, Document::RefreshedSpec).await;
    let definition = docs_config("docs", "https://docs.test", &spec.url);
    let refresh = async {
        spec.started.notified().await;
        live.load_servers_from_config(&definition, None)
            .await
            .unwrap();
        spec.resume.notify_one();
    };
    run_overlapping(&live, &definition, refresh).await.unwrap();
    assert_retired(&live, "docs", "read");
    assert_routes(&live, "id", "docs", "write").await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn reversed_config_invalidations() {
    let live = startup_registry();
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let path = operation_spec(&dir, "read").await;
    let (old, old_calls) = upstream(&mut tasks, "old").await;
    let first = docs_config("docs", &old, &path);
    let provider = delayed_document(&mut tasks, Document::OAuth).await;
    let replacement = oauth_config(&provider.url, &path);
    let reversed = async {
        provider.started.notified().await;
        // The second load installs first because the first is still discovering endpoints.
        live.load_servers_from_config(&first, None).await.unwrap();
        assert_eq!(registered_urls(&live).await, [Some(old)]);
        assert_routes(&live, "id", "docs", "read").await;
        provider.resume.notify_one();
    };
    run_overlapping(&live, &replacement, reversed)
        .await
        .unwrap();
    assert_eq!(registered_urls(&live).await, [Some(provider.url)]);
    let current = Arc::clone(&live.parts.sink.latest.lock().unwrap()["id"]);
    let registered = snapshot(&live).await;
    assert!(current.installed(&registered, "id").is_some());
    assert_routes(&live, "id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "new");
    assert_eq!(old_calls.load(Ordering::SeqCst), 0);
    tasks.shutdown().await;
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
    let pending = delayed_document(&mut tasks, Document::OpenApi).await;
    let initial = docs_config("old", &old_url, &spec);
    live.load_servers_from_config(&initial, None).await.unwrap();
    assert_eq!(invoke(&live, "old-write").await, "original");
    let replacement = docs_config("new", &new_url, &pending.url);
    let unrelated = async {
        pending.started.notified().await;
        assert_server_name(&live, "id", "new").await;
        assert_retired(&live, "old", "write");
        let other =
            serde_json::from_str(r#"{"other":{"transport":"http","url":"https://other.test"}}"#)
                .unwrap();
        live.load_servers_from_config(&other, None).await.unwrap();
        assert_retired(&live, "old", "write");
        pending.resume.notify_one();
    };
    run_overlapping(&live, &replacement, unrelated)
        .await
        .unwrap();
    assert_retired(&live, "old", "write");
    assert_routes(&live, "id", "new", "read").await;
    assert_eq!(invoke(&live, "new-read").await, "replacement");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
}

fn oauth_config(url: &str, path: &str) -> JsonValue {
    serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"id","transport":"http","url":"{url}","spec_path":"{path}","auth_type":"oauth2","oauth2_flow":"authorization_code"}}}}"#
    )).unwrap()
}

async fn start_old_provider(live: &McpRegistry, tasks: &mut JoinSet<()>) -> Arc<Notify> {
    let old = delayed_document(tasks, Document::OAuth).await;
    let first = oauth_config(&old.url, "");
    live.load_servers_from_config(&first, None).await.unwrap();
    timeout(Duration::from_secs(5), old.started.notified())
        .await
        .unwrap();
    old.resume
}

#[tokio::test]
async fn discovery_during_replacement() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let resume = start_old_provider(&live, &mut tasks).await;
    let provider = delayed_document(&mut tasks, Document::OAuth).await;
    provider.resume.notify_one();
    let new = &provider.url;
    let spec = delayed_document(&mut tasks, Document::OpenApi).await;
    let replacement = oauth_config(new, &spec.url);
    let request = async {
        spec.started.notified().await;
        let current = snapshot(&live).await;
        let server = current.server_by_id("id", None).unwrap();
        drop(live.slots.prime_one(server).unwrap());
        provider.started.notified().await;
        spec.resume.notify_one();
    };
    run_overlapping(&live, &replacement, request).await.unwrap();
    resume.notify_one();
    live.parts.tasks.close();
    timeout(Duration::from_secs(10), live.parts.tasks.wait())
        .await
        .unwrap();
    let published = snapshot(&live).await;
    let server = published.server_by_id("id", None).unwrap();
    assert_eq!(server.fields.url.as_deref(), Some(new.as_str()));
    assert_eq!(
        server.fields.authorization_url,
        Some(format!("{new}/authorize"))
    );
    assert_eq!(server.fields.token_url, Some(format!("{new}/token")));
    assert_routes(&live, "id", "docs", "read").await;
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
async fn failed_refresh_keeps_handler() {
    let live = registry(&config());
    let dir = TempDir::new().unwrap();
    let read = operation_spec(&dir, "read").await;
    let write = operation_spec(&dir, "write").await;
    let mut tasks = JoinSet::new();
    let (url, _) = upstream(&mut tasks, "original").await;
    let initial = docs_config("docs", &url, &read);
    live.load_servers_from_config(&initial, None).await.unwrap();
    let original = live.tools.get_tool("docs-read").unwrap();
    assert_routes(&live, "id", "docs", "read").await;

    fs::remove_file(&read).await.unwrap();
    let docs = initial.get("docs").unwrap();
    let refresh = serde_json::from_str(&format!(r#"{{
        "archive":{{"server_id":"writer","transport":"http","url":"https://archive.test","spec_path":"{write}"}},
        "docs":{docs}
    }}"#)).unwrap();
    let error = live
        .load_servers_from_config(&refresh, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::OpenApi { server, .. }) if server == "docs"
    ));
    assert!(live.tools.get_tool("archive-write").is_some());
    assert_routes(&live, "writer", "archive", "write").await;
    let kept = live.tools.get_tool("docs-read").unwrap();
    assert!(Arc::ptr_eq(&original.handler, &kept.handler));
    assert_routes(&live, "id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "original");
    tasks.shutdown().await;
}

#[tokio::test]
async fn failed_spec_relabels_live_row() {
    let live = registry(&config());
    let dir = TempDir::new().unwrap();
    let read = operation_spec(&dir, "read").await;
    let mut tasks = JoinSet::new();
    let (url, _) = upstream(&mut tasks, "database").await;
    let mut row = server_row(&url);
    row.alias = Some("docs".to_owned());
    row.spec_path = Some(read.clone());
    live.add(&row).await.unwrap();
    assert_routes(&live, &row.server_id, "docs", "read").await;

    fs::remove_file(&read).await.unwrap();
    let config_file = docs_config("docs", "https://config.test", &read);
    let error = live
        .load_servers_from_config(&config_file, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::OpenApi { .. })
    ));
    assert_server_name(&live, "id", "docs").await;
    assert_routes(&live, &row.server_id, "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "database");
    tasks.shutdown().await;
}

#[tokio::test]
async fn failed_replacement_retries() {
    let live = registry(&config());
    let dir = TempDir::new().unwrap();
    let path = operation_spec(&dir, "read").await;
    let mut tasks = JoinSet::new();
    let (old, calls) = upstream(&mut tasks, "old").await;
    let (new, _) = upstream(&mut tasks, "new").await;
    let first = docs_config("docs", &old, &path);
    live.load_servers_from_config(&first, None).await.unwrap();
    assert_eq!(invoke(&live, "docs-read").await, "old");
    let next = docs_config("docs", &new, &path);
    fs::write(&path, "invalid").await.unwrap();
    let error = live
        .load_servers_from_config(&next, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::OpenApi { .. })
    ));
    assert_retired(&live, "docs", "read");
    operation_spec(&dir, "read").await;
    live.load_servers_from_config(&next, None).await.unwrap();
    assert_routes(&live, "id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "new");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
}

#[tokio::test]
async fn failed_spec_retry_keeps_order() {
    let live = registry(&config());
    let dir = TempDir::new().unwrap();
    let mut tasks = JoinSet::new();
    let (url, calls) = upstream(&mut tasks, "foo response").await;
    let archive_path = operation_spec(&dir, "foo-read").await;
    let foo_path = operation_spec(&dir, "write").await;
    let archive = format!(
        r#""archive":{{"server_id":"archive-id","transport":"http","url":"https://archive.test","spec_path":"{archive_path}"}}"#
    );
    let foo = format!(
        r#""foo":{{"server_id":"foo-id","transport":"http","url":"{url}","spec_path":"{foo_path}"}}"#
    );
    reject_first_archive_spec(&live, &archive, &archive_path).await;
    let writer = serde_json::from_str(&format!("{{{foo}}}")).unwrap();
    live.load_servers_from_config(&writer, None).await.unwrap();
    assert_routes(&live, "foo-id", "foo", "write").await;

    operation_spec(&dir, "foo-read").await;
    let read = operation_spec(&dir, "read").await;
    fs::copy(read, foo_path).await.unwrap();
    let retry = serde_json::from_str(&format!("{{{archive},{foo}}}")).unwrap();
    live.load_servers_from_config(&retry, None).await.unwrap();
    assert!(live.tools.get_tool("archive-foo-read").is_some());
    assert_routes(&live, "foo-id", "foo", "read").await;
    assert_eq!(owner_id(&live, "archive-foo-read").await, "archive-id");
    virtual_read(&live).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
}

async fn owner_id(live: &McpRegistry, name: &str) -> String {
    let held = live.servers.read().await;
    let owners = live.owners.read().unwrap();
    let server = held
        .server_for_tool_name(name, &owners, &live.prefixes, &live.parts.stdio)
        .unwrap();
    server.fields.server_id.clone()
}

async fn reject_first_archive_spec(live: &McpRegistry, entry: &str, path: &str) {
    fs::remove_file(path).await.unwrap();
    let broken = serde_json::from_str(&format!("{{{entry}}}")).unwrap();
    let error = live
        .load_servers_from_config(&broken, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::OpenApi { .. })
    ));
    assert_server_name(live, "archive-id", "archive").await;
    assert_retired(live, "archive", "foo-read");
}

#[tokio::test]
async fn refresh_replaces_bare_claim() {
    let live = registry(&config());
    let dir = TempDir::new().unwrap();
    let mut tasks = JoinSet::new();
    let (first, first_calls) = upstream(&mut tasks, "first").await;
    let (second, second_calls) = upstream(&mut tasks, "second").await;
    let write = operation_spec(&dir, "write").await;
    let overlapping = operation_spec(&dir, "foo-read").await;
    let servers = serde_json::from_str(&format!(r#"{{
        "first":{{"server_id":"first-id","alias":"foo","transport":"http","url":"{first}","spec_path":"{write}"}},
        "second":{{"server_id":"second-id","alias":"foo","transport":"http","url":"{second}","spec_path":"{overlapping}"}},
        "archive":{{"server_id":"archive-id","transport":"http","url":"https://archive.test"}}
    }}"#)).unwrap();
    load_discovery_claim(&live, &servers).await;
    refresh_shared_specs(&live, &servers, &dir, &write, &overlapping).await;
    assert_routes(&live, "second-id", "foo", "read").await;
    assert_eq!(invoke(&live, "foo-read").await, "second");
    assert_eq!(first_calls.load(Ordering::SeqCst), 0);
    assert_eq!(second_calls.load(Ordering::SeqCst), 1);
    assert_retired(&live, "foo", "write");
    assert!(live.tools.get_tool("foo-foo-read").is_none());
    tasks.shutdown().await;
}

async fn refresh_shared_specs(
    live: &McpRegistry,
    servers: &JsonValue,
    dir: &TempDir,
    first: &str,
    second: &str,
) {
    let read = operation_spec(dir, "read").await;
    fs::copy(&read, first).await.unwrap();
    fs::copy(&read, second).await.unwrap();
    live.load_servers_from_config(servers, None).await.unwrap();
    live.parts.tasks.close();
    live.parts.tasks.wait().await;
}

async fn load_discovery_claim(live: &McpRegistry, servers: &JsonValue) {
    live.load_servers_from_config(servers, None).await.unwrap();
    assert_routes(live, "second-id", "foo", "foo-read").await;
    start_discovery(live, Arc::new(LocalLister(Arc::clone(&live.tools))));
    let tracker = &live.parts.tasks;
    tracker.close();
    tracker.wait().await;
    tracker.reopen();
    assert_eq!(live.owners.read().unwrap().mapping["foo-read"], "archive");
}

#[tokio::test]
async fn ready_spec_precedes_next_fetch() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let dir = TempDir::new().unwrap();
    let pending = delayed_document(&mut tasks, Document::OpenApi).await;
    let (writer, _) = upstream(&mut tasks, "writer").await;
    let write = operation_spec(&dir, "write").await;
    let spec = &pending.url;
    let servers = serde_json::from_str(&format!(r#"{{
        "archive":{{"server_id":"writer","transport":"http","url":"{writer}","spec_path":"{write}"}},
        "docs":{{"server_id":"reader","transport":"http","url":"https://docs.test","spec_path":"{spec}"}}
    }}"#)).unwrap();
    let dispatch = async {
        pending.started.notified().await;
        assert_routes(&live, "writer", "archive", "write").await;
        assert_eq!(invoke(&live, "archive-write").await, "writer");
        assert_retired(&live, "docs", "read");
        pending.resume.notify_one();
    };
    run_overlapping(&live, &servers, dispatch).await.unwrap();
    assert_routes(&live, "reader", "docs", "read").await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn queued_writer_keeps_ready_spec() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let first = delayed_document(&mut tasks, Document::OpenApi).await;
    let second = delayed_document(&mut tasks, Document::OpenApi).await;
    let (writer, _) = upstream(&mut tasks, "writer").await;
    let (archive, docs) = (&first.url, &second.url);
    let servers = serde_json::from_str(&format!(r#"{{
        "archive":{{"server_id":"writer","transport":"http","url":"{writer}","spec_path":"{archive}"}},
        "docs":{{"server_id":"reader","transport":"http","url":"https://docs.test","spec_path":"{docs}"}}
    }}"#)).unwrap();
    let contention = publish_with_writer(&live, &servers, &first, &second);
    timeout(Duration::from_secs(10), contention).await.unwrap();
    assert_routes(&live, "reader", "docs", "read").await;
    tasks.shutdown().await;
}

async fn publish_with_writer(
    live: &McpRegistry,
    servers: &JsonValue,
    first: &PendingDocument,
    second: &PendingDocument,
) {
    let mut load = Box::pin(live.load_servers_from_config(servers, None));
    until_notified(load.as_mut(), &first.started).await;
    first.resume.notify_one();
    let reading = live.servers.try_read().unwrap();
    let mut admin = Box::pin(live.servers.write());
    poll_fn(|context| {
        assert!(load.as_mut().poll(context).is_pending());
        // Tokio refuses new readers only once the docs writer is queued.
        if live.servers.try_read().is_ok() {
            return Poll::Pending;
        }
        assert!(admin.as_mut().poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
    // The docs writer waits behind this guard, so the finished archive spec must already serve.
    for name in ["read", "archive-read"] {
        let owners = live.owners.read().unwrap();
        let owner = reading.server_for_tool_name(name, &owners, &live.prefixes, &live.parts.stdio);
        assert_eq!(owner.unwrap().fields.server_id, "writer");
    }
    assert_eq!(invoke(live, "archive-read").await, "writer");
    drop(reading);
    let inspect = async {
        let held = admin.await;
        assert!(held.is_config_declared_server("reader"));
        assert!(live.tools.get_tool("archive-read").is_some());
        drop(held);
        second.started.notified().await;
        assert_routes(live, "writer", "archive", "read").await;
        assert_eq!(invoke(live, "archive-read").await, "writer");
        second.resume.notify_one();
    };
    let (result, ()) = tokio::join!(load, inspect);
    result.unwrap();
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
        "docs":{{"server_id":"reader","transport":"http","url":"https://docs.test","spec_path":"{read}","upstream_token_header":" X-Upstream "}},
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

async fn drain(live: &McpRegistry) {
    let tracker = &live.parts.tasks;
    tracker.close();
    timeout(Duration::from_secs(10), tracker.wait())
        .await
        .unwrap();
    tracker.reopen();
}

#[tokio::test]
async fn config_discovers_once() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let (url, probes) = upstream(&mut tasks, "no metadata").await;
    let spec = delayed_document(&mut tasks, Document::OpenApi).await;
    let servers = oauth_config(&format!("{url}/tool"), &spec.url);
    let passive = async {
        spec.started.notified().await;
        drain(&live).await;
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        spec.resume.notify_one();
    };
    run_overlapping(&live, &servers, passive).await.unwrap();
    drain(&live).await;
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    // A second caller inside the failure backoff shares the finished attempt.
    let current = snapshot(&live).await;
    let server = current.server_by_id("id", None).unwrap();
    assert!(live.slots.prime_one(server).is_some());
    drain(&live).await;
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
}

#[tokio::test]
async fn database_row_keeps_discovery() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let (provider, probes) = upstream(&mut tasks, "no metadata").await;
    let spec = delayed_document(&mut tasks, Document::OpenApi).await;
    let pending = &spec.url;
    let tool = format!("{provider}/tool");
    let servers = serde_json::from_str(&format!(r#"{{
        "docs":{{"server_id":"docs-id","transport":"http","url":"https://docs.test","spec_path":"{pending}"}},
        "shadowed":{{"server_id":"github-id","transport":"http","url":"{tool}","auth_type":"oauth2","oauth2_flow":"authorization_code"}}
    }}"#)).unwrap();
    let mut row = server_row(&tool);
    row.auth_type = Some(MCPAuth::Oauth2);
    let admin = async {
        spec.started.notified().await;
        live.add(&row).await.unwrap();
        drain(&live).await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        spec.resume.notify_one();
    };
    let error = run_overlapping(&live, &servers, admin).await.unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::CollisionDatabase { server_id, .. }) if server_id == "github-id"
    ));
    drain(&live).await;
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    assert_server_name(&live, "github-id", "github").await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn startup_fetch_keeps_database_row() {
    let live = startup_registry();
    let mut tasks = JoinSet::new();
    let provider = delayed_document(&mut tasks, Document::OAuth).await;
    let servers = oauth_config(&provider.url, "");
    let mut row = server_row("https://database.test/mcp");
    row.server_id = "id".to_owned();
    let admin = async {
        provider.started.notified().await;
        live.add(&row).await.unwrap();
        provider.resume.notify_one();
    };
    run_overlapping(&live, &servers, admin).await.unwrap();
    assert!(live.servers.read().await.is_config_declared_server("id"));
    assert_server_name(&live, "id", "github").await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn stale_dcr_skips_discovery() {
    let (database, mut live) = db_registry().await;
    live.parts.spec_fetcher.validation = false;
    let seed = r#"INSERT INTO "LiteLLM_MCPServerOAuthClient" (server_id, credentials)
                  VALUES ('id', '{"client_id":"persisted"}')"#;
    database.execute(seed, &[]).await.unwrap();
    let mut tasks = JoinSet::new();
    let (old, old_probes) = upstream(&mut tasks, "old").await;
    let (new, new_probes) = upstream(&mut tasks, "new").await;
    let spec = delayed_document(&mut tasks, Document::OpenApi).await;
    let old_url = format!("{old}/tool");
    let new_url = format!("{new}/tool");
    let first = oauth_config(&old_url, "");
    let replacement = oauth_config(&new_url, &spec.url);
    // With no spec or inline discovery, the first I/O is the persisted client lookup.
    let mut older = Box::pin(live.load_servers_from_config(&first, None));
    assert!(older.as_mut().now_or_never().is_none());
    assert_eq!(registered_urls(&live).await, [Some(old_url)]);
    let finish_older = async {
        spec.started.notified().await;
        older.await.unwrap();
        drain(&live).await;
        assert_eq!(old_probes.load(Ordering::SeqCst), 0);
        assert_eq!(new_probes.load(Ordering::SeqCst), 0);
        assert_eq!(registered_urls(&live).await, [Some(new_url)]);
        spec.resume.notify_one();
    };
    run_overlapping(&live, &replacement, finish_older)
        .await
        .unwrap();
    drain(&live).await;
    assert_eq!(new_probes.load(Ordering::SeqCst), 1);
    let current = snapshot(&live).await;
    let server = current.server_by_id("id", None).unwrap();
    assert_eq!(server.fields.client_id.as_deref(), Some("persisted"));
    tasks.shutdown().await;
    database.close().await.unwrap();
}

#[tokio::test]
async fn superseded_load_skips_discovery() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let (url, probes) = upstream(&mut tasks, "no metadata").await;
    let earlier = delayed_document(&mut tasks, Document::OpenApi).await;
    let later = delayed_document(&mut tasks, Document::OpenApi).await;
    let pending = &earlier.url;
    let plain: JsonValue = serde_json::from_str(&format!(r#"{{
        "plain":{{"server_id":"id","transport":"http","url":"https://plain.test"}},
        "archive":{{"server_id":"archive-id","transport":"http","url":"https://archive.test","spec_path":"{pending}"}}
    }}"#)).unwrap();
    let oauth = oauth_config(&format!("{url}/tool"), &later.url);
    let finished = Notify::new();
    let first = async {
        let result = live.load_servers_from_config(&plain, None).await;
        finished.notify_one();
        result
    };
    let second = async {
        earlier.started.notified().await;
        live.load_servers_from_config(&oauth, None).await
    };
    // The earlier load ends while the later one still stages its OAuth2 replacement of id.
    let control = async {
        later.started.notified().await;
        earlier.resume.notify_one();
        finished.notified().await;
        drain(&live).await;
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        later.resume.notify_one();
    };
    let (first_result, second_result, ()) = Box::pin(timeout(Duration::from_secs(10), async {
        tokio::join!(first, second, control)
    }))
    .await
    .unwrap();
    first_result.unwrap();
    second_result.unwrap();
    drain(&live).await;
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
}

fn endpoint_configs(url: &str, archive: &str) -> (JsonValue, JsonValue) {
    let docs = format!(
        r#""docs":{{"server_id":"id","transport":"http","url":"{url}/tool","auth_type":"oauth2","oauth2_flow":"authorization_code""#
    );
    let unresolved = serde_json::from_str(&format!(r#"{{
        "archive":{{"server_id":"archive-id","transport":"http","url":"https://archive.test","spec_path":"{archive}"}},
        {docs}}}
    }}"#)).unwrap();
    let explicit = serde_json::from_str(&format!(
        r#"{{{docs},"authorization_url":"https://auth.test/authorize","token_url":"https://auth.test/token"}}}}"#
    ))
    .unwrap();
    (unresolved, explicit)
}

#[tokio::test]
async fn reversed_install_discovers_live() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let (url, probes) = upstream(&mut tasks, "no metadata").await;
    let archive = delayed_document(&mut tasks, Document::OpenApi).await;
    let (unresolved, explicit) = endpoint_configs(&url, &archive.url);
    // The later load installs id first, then the earlier one replaces it with a definition that needs discovery.
    let later = async {
        archive.started.notified().await;
        live.load_servers_from_config(&explicit, None)
            .await
            .unwrap();
        drain(&live).await;
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        archive.resume.notify_one();
    };
    run_overlapping(&live, &unresolved, later).await.unwrap();
    drain(&live).await;
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
}

fn staged_oauth(url: &str, spec: &str) -> JsonValue {
    serde_json::from_str(&format!(r#"{{
        "docs":{{"server_id":"id","transport":"http","url":"{url}/tool","auth_type":"oauth2","oauth2_flow":"authorization_code"}},
        "archive":{{"server_id":"archive-id","transport":"http","url":"https://archive.test","spec_path":"{spec}"}}
    }}"#)).unwrap()
}

#[tokio::test]
async fn identical_load_skips_discovery() {
    let mut live = registry(&config());
    live.parts.spec_fetcher.validation = false;
    let mut tasks = JoinSet::new();
    let (url, probes) = upstream(&mut tasks, "no metadata").await;
    let earlier = delayed_document(&mut tasks, Document::OpenApi).await;
    let later = delayed_document(&mut tasks, Document::OpenApi).await;
    let first = staged_oauth(&url, &earlier.url);
    let second = staged_oauth(&url, &later.url);
    let finished = Notify::new();
    let older = async {
        let result = live.load_servers_from_config(&first, None).await;
        finished.notify_one();
        result
    };
    let newer = async {
        earlier.started.notified().await;
        live.load_servers_from_config(&second, None).await
    };
    // The older load ends while the newer one, which installed the same definition of id, still fetches a spec.
    let control = async {
        later.started.notified().await;
        earlier.resume.notify_one();
        finished.notified().await;
        drain(&live).await;
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        later.resume.notify_one();
    };
    let (older_result, newer_result, ()) = Box::pin(timeout(Duration::from_secs(10), async {
        tokio::join!(older, newer, control)
    }))
    .await
    .unwrap();
    older_result.unwrap();
    newer_result.unwrap();
    drain(&live).await;
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
}

#[tokio::test]
async fn failed_load_skips_discovery() {
    let live = registry(&config());
    let mut tasks = JoinSet::new();
    let (url, probes) = upstream(&mut tasks, "no metadata").await;
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("missing.json");
    let servers = staged_oauth(&url, missing.to_str().unwrap());
    let error = live
        .load_servers_from_config(&servers, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::OpenApi { .. })
    ));
    drain(&live).await;
    assert_eq!(probes.load(Ordering::SeqCst), 0);
    tasks.shutdown().await;
}

#[tokio::test]
async fn rejected_reload_keeps_config_tools() {
    let (database, live) = db_registry().await;
    let dir = TempDir::new().unwrap();
    let mut tasks = JoinSet::new();
    let (url, _) = upstream(&mut tasks, "original").await;
    let read = operation_spec(&dir, "read").await;
    let servers = serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"pinned","transport":"http","url":"{url}","spec_path":"{read}"}}}}"#
    ))
    .unwrap();
    live.load_servers_from_config(&servers, None).await.unwrap();
    let original = live.tools.get_tool("docs-read").unwrap();
    let write = operation_spec(&dir, "write").await;
    insert_server(&database, "pinned", "override", "https://api.test", &write).await;
    live.reload().await.unwrap();
    // The database row claims the pinned ID, so the replacement is rejected before it touches any handler.
    let error = live
        .load_servers_from_config(&servers, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        McpRegistryError::Config(ConfigError::CollisionDatabase { server_id, .. }) if server_id == "pinned"
    ));
    delete_server(&database, "pinned").await;
    live.reload().await.unwrap();
    let restored = live.tools.get_tool("docs-read").unwrap();
    assert!(Arc::ptr_eq(&original.handler, &restored.handler));
    assert_eq!(invoke(&live, "docs-read").await, "original");
    tasks.shutdown().await;
    database.close().await.unwrap();
}
