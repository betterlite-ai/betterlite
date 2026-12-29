#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode as AxumStatus;
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::api::mcp_client_resources::types::Prompt;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_mcp::config_loader::ports::InstructionsCache;
use betterlite_mcp::oauth_discovery::fetch::MetadataFetcher as _;
use betterlite_mcp::oauth_metadata_cache::CacheKey;
use betterlite_mcp::registry_reload::ports::{
    CacheInvalidator as _, ServerRows as _, ToolListError, ToolLister as _,
};
use betterlite_mcp::server_build::Decryptor as _;
use betterlite_mcp::server_record::MCPServer;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server_mcp::mcp::server_admin::ports::McpRegistryAdmin as _;
use betterlite_server_mcp::mcp::server_writes::DeletedServer;
use betterlite_server_mcp::mcp::upstream_discovery::DiscoveryError;
use betterlite_server_mcp::mcp::upstream_discovery::key::DiscoveryKey;
use secrecy::SecretString;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;

use super::ports::{BoxedToolLister, DbServerRows, HttpMetadataFetcher, ListedTools};
use super::{McpRegistry, McpRegistryInputs};

#[derive(Default)]
struct CountingInstructions {
    clears: AtomicUsize,
}

impl InstructionsCache for CountingInstructions {
    fn clear(&self) {
        self.clears.fetch_add(1, Ordering::SeqCst);
    }
}

struct EmptyLister;

impl BoxedToolLister for EmptyLister {
    fn list_tools<'call>(&'call self, _server: &'call MCPServer) -> ListedTools<'call> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap()
}

fn client() -> Arc<ProxiedClient> {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    Arc::new(ProxiedClient::build(base_builder(), &policy, TransportLimits::DEFAULT).unwrap())
}

fn cipher() -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("test-salt")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

fn registry(config: &Config) -> McpRegistry {
    McpRegistry::new(McpRegistryInputs {
        config,
        db: None,
        http: client(),
        environment: &BTreeMap::new(),
        tasks: TaskTracker::new(),
    })
    .unwrap()
}

#[test]
fn byok_cache_has_litellm_limits() {
    let loaded = config();
    let worker = Arc::new(registry(&loaded));
    let reader = Arc::clone(&worker);
    let subscriber = Arc::clone(&worker);
    assert_eq!(worker.byok_credentials.max_size, 4096_usize);
    assert_eq!(worker.byok_credentials.ttl, Duration::from_secs(60));
    assert!(worker.byok_credentials.entries.lock().unwrap().is_empty());
    assert!(Arc::ptr_eq(
        &reader.byok_credentials,
        &subscriber.byok_credentials
    ));

    reader
        .byok_credentials
        .cache_byok_credential("user", "server", None);
    let peer = registry(&loaded);
    assert!(
        peer.byok_credentials
            .get_cached_byok_credential("user", "server")
            .is_none()
    );
    assert!(
        subscriber
            .byok_credentials
            .get_cached_byok_credential("user", "server")
            .is_some()
    );
}

#[tokio::test]
async fn mcp_config_load_and_reload_share_the_readers_registry() {
    let loaded = config();
    let registry = registry(&loaded);
    let instructions = Arc::new(CountingInstructions::default());
    let installed: Arc<dyn InstructionsCache> = Arc::<CountingInstructions>::clone(&instructions);
    assert!(registry.instructions.cache.set(installed).is_ok());
    let servers: JsonValue = serde_json::from_str(
        r#"{"github": {"url": "https://mcp.example.com/mcp", "transport": "http"}}"#,
    )
    .unwrap();
    let aliases: JsonValue = serde_json::from_str(r#"{"gh": "github"}"#).unwrap();
    registry
        .load_servers_from_config(&servers, Some(&aliases))
        .await
        .unwrap();
    registry.reload_servers_from_database().await.unwrap();
    let held = registry.servers.read().await;
    let names: Vec<&str> = held
        .get_registry()
        .iter()
        .map(|server| server.fields.name.as_str())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    let configured = registry.config_servers.read().unwrap();
    let server = configured.values().next().unwrap();
    assert_eq!(server.fields.alias.as_deref(), Some("gh"));
    assert_eq!(server.fields.server_name.as_deref(), Some("github"));
    assert_eq!(instructions.clears.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn mcp_config_load_refuses_a_list_for_the_servers_mapping() {
    let loaded = config();
    let registry = registry(&loaded);
    let error = registry
        .load_servers_from_config(&json!(["github"]), None)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("mcp_servers must be a mapping"),
        "{error}"
    );
}

#[tokio::test]
async fn mcp_server_rows_read_nothing_without_a_database() {
    let rows = DbServerRows {
        db: Arc::new(OnceCell::new()),
        cipher: Arc::new(cipher()),
    };
    assert!(rows.find_active().await.unwrap().is_empty());
}

#[tokio::test]
async fn mcp_invalidator_drops_one_server_from_every_cache() {
    let loaded = config();
    let registry = registry(&loaded);
    let fetches = Arc::new(AtomicUsize::new(0));
    list_prompts(&registry, "srv-1", &fetches).await;
    list_prompts(&registry, "srv-2", &fetches).await;
    list_prompts(&registry, "srv-1", &fetches).await;
    assert_eq!(fetches.load(Ordering::SeqCst), 2, "the repeat is cached");
    let key = CacheKey {
        server_id: "srv-1".to_owned(),
        resource_url: "https://mcp.example.com/mcp".to_owned(),
    };
    let slot = registry.oauth_metadata.enter_fetch(&key).await;
    registry.parts.invalidator.invalidate_server("srv-1");
    drop(slot);
    assert_eq!(registry.oauth_metadata.generation("srv-1"), 1);
    list_prompts(&registry, "srv-1", &fetches).await;
    list_prompts(&registry, "srv-2", &fetches).await;
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        3,
        "only srv-1 is fetched again"
    );
}

async fn list_prompts(registry: &McpRegistry, server_id: &str, fetches: &Arc<AtomicUsize>) {
    let counter = Arc::clone(fetches);
    let fetch = async move {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok::<Vec<Prompt>, DiscoveryError>(Vec::new())
    };
    let key = DiscoveryKey(server_id.to_owned(), None);
    registry.lists.prompts.get(key, fetch).await.unwrap();
}

#[tokio::test]
async fn mcp_fetcher_returns_a_non_2xx_answer_as_a_document() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let application = Router::new().route(
        "/.well-known/oauth-protected-resource",
        get(|| async { (AxumStatus::NOT_FOUND, "missing") }),
    );
    let mut server = JoinSet::new();
    server.spawn(async move { axum::serve(listener, application).await.unwrap() });
    let fetcher = HttpMetadataFetcher { client: client() };
    let url = format!("http://{address}/.well-known/oauth-protected-resource");
    let headers = [("accept".to_owned(), "application/json".to_owned())];
    let document = fetcher
        .get_json(&url, &headers, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(document.status.as_u16(), 404);
    assert_eq!(document.body, b"missing");
    server.abort_all();
}

#[test]
fn mcp_cipher_decryptor_leaves_plain_text_alone() {
    assert_eq!(cipher().decrypt("plain-value", "api_key"), "plain-value");
}

#[test]
fn mcp_instructions_cell_forwards_clear_only_after_set() {
    let loaded = config();
    let registry = registry(&loaded);
    let instructions = Arc::new(CountingInstructions::default());
    registry.instructions.clear();
    assert_eq!(instructions.clears.load(Ordering::SeqCst), 0);
    let installed: Arc<dyn InstructionsCache> = Arc::<CountingInstructions>::clone(&instructions);
    assert!(registry.instructions.cache.set(installed).is_ok());
    registry.instructions.clear();
    assert_eq!(instructions.clears.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mcp_tool_lister_cell_fails_until_a_lister_is_installed() {
    let loaded = config();
    let registry = registry(&loaded);
    let server: MCPServer = serde_json::from_str(
        r#"{"server_id":"srv-1","name":"docs","transport":"http","url":"https://mcp.test"}"#,
    )
    .unwrap();
    let missing = registry.lister.list_tools(&server).await.unwrap_err();
    assert!(matches!(missing, ToolListError::Failed(_)), "{missing}");
    let installed: Arc<dyn BoxedToolLister> = Arc::new(EmptyLister);
    assert!(registry.lister.lister.set(installed).is_ok());
    assert!(
        registry
            .lister
            .list_tools(&server)
            .await
            .unwrap()
            .is_empty()
    );
}

fn server_row(url: &str) -> McpServerTable {
    serde_json::from_str(&format!(
        r#"{{"server_id":"github-id","server_name":"github","url":"{url}","transport":"http"}}"#
    ))
    .unwrap()
}

async fn registered_urls(registry: &McpRegistry) -> Vec<Option<String>> {
    registry
        .servers
        .read()
        .await
        .get_registry()
        .iter()
        .map(|server| server.fields.url.clone())
        .collect()
}

#[tokio::test]
async fn mcp_admin_add_and_update_change_the_registered_server() {
    let loaded = config();
    let registry = registry(&loaded);
    registry
        .add(&server_row("https://one.example.com/mcp"))
        .await
        .unwrap();
    assert_eq!(
        registered_urls(&registry).await,
        [Some("https://one.example.com/mcp".to_owned())]
    );
    registry
        .update(&server_row("https://two.example.com/mcp"))
        .await
        .unwrap();
    assert_eq!(
        registered_urls(&registry).await,
        [Some("https://two.example.com/mcp".to_owned())]
    );
}

#[tokio::test]
async fn mcp_admin_remove_drops_the_deleted_server() {
    let loaded = config();
    let registry = registry(&loaded);
    registry
        .add(&server_row("https://one.example.com/mcp"))
        .await
        .unwrap();
    let deleted = DeletedServer {
        server_id: "github-id".to_owned(),
        server_name: Some("github".to_owned()),
    };
    registry.remove(&deleted).await.unwrap();
    assert!(registered_urls(&registry).await.is_empty());
}

#[tokio::test]
async fn mcp_admin_reload_replaces_the_servers_with_the_database_rows() {
    let loaded = config();
    let registry = registry(&loaded);
    registry
        .add(&server_row("https://one.example.com/mcp"))
        .await
        .unwrap();
    registry.reload().await.unwrap();
    assert!(registered_urls(&registry).await.is_empty());
}

#[tokio::test]
async fn mcp_display_names_exclude_database_only_servers() {
    let registry = registry(&config());
    registry
        .add(&server_row("https://db.example.org/mcp"))
        .await
        .unwrap();
    let config_servers: JsonValue = serde_json::from_str(
        r#"{"docs":{"transport":"http","url":"https://docs.example.org/mcp"}}"#,
    )
    .unwrap();
    registry
        .load_servers_from_config(&config_servers, None)
        .await
        .unwrap();
    assert_eq!(registry.servers.read().await.get_registry().len(), 2);
    let names = registry.config_servers.read().unwrap();
    assert_eq!(names.len(), 1);
    assert_eq!(
        names.values().next().unwrap().fields.server_name.as_deref(),
        Some("docs")
    );
    assert!(!names.contains_key("github-id"));
}

#[tokio::test]
async fn discovery_drains_after_removal() {
    use tokio::{sync::Notify, time::timeout};
    struct Pending(Notify, Notify);
    impl BoxedToolLister for Pending {
        fn list_tools<'call>(&'call self, _server: &'call MCPServer) -> ListedTools<'call> {
            Box::pin(async {
                self.0.notify_one();
                self.1.notified().await;
                Ok(serde_json::from_str(r#"[{"name":"github-late"}]"#).unwrap())
            })
        }
    }
    let registry = registry(&config());
    registry
        .add(&server_row("https://one.example.com/mcp"))
        .await
        .unwrap();
    let pending = Arc::new(Pending(Notify::new(), Notify::new()));
    start_discovery(&registry, Arc::<Pending>::clone(&pending));
    timeout(Duration::from_secs(5), pending.0.notified())
        .await
        .unwrap();
    start_discovery(&registry, Arc::new(EmptyLister));
    let tracker = &registry.parts.tasks;
    assert_eq!(tracker.len(), 1);
    let mut owners = BTreeMap::from([
        ("github-old".to_owned(), "github".to_owned()),
        ("keep".to_owned(), "elsewhere".to_owned()),
    ]);
    registry.owners.write().unwrap().mapping.clone_from(&owners);
    registry.reload_servers_from_database().await.unwrap();
    owners.remove("github-old");
    pending.1.notify_one();
    tracker.close();
    timeout(Duration::from_secs(5), tracker.wait())
        .await
        .unwrap();
    assert_eq!(registry.owners.read().unwrap().mapping, owners);
}

#[tokio::test]
async fn config_refresh_uses_installed_lister() {
    struct Count(AtomicUsize);
    impl BoxedToolLister for Count {
        fn list_tools<'call>(&'call self, _server: &'call MCPServer) -> ListedTools<'call> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Vec::new()) })
        }
    }
    let registry = registry(&config());
    let count = Arc::new(Count(AtomicUsize::new(0)));
    start_discovery(&registry, Arc::<Count>::clone(&count));
    let tracker = &registry.parts.tasks;
    tracker.close();
    tracker.wait().await;
    tracker.reopen();
    let servers = serde_json::from_str(
        r#"{"github":{"url":"https://mcp.example.com/mcp","transport":"http"}}"#,
    )
    .unwrap();
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    registry.parts.tasks.close();
    registry.parts.tasks.wait().await;
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn staged_handlers_replace_only_their_owners() {
    use betterlite_mcp::config_loader::ports::OpenApiToolSink as _;
    use betterlite_mcp::registry_reload::ports::ToolRegistrySink as _;
    let registry = config_with_petstore().await;
    let sink = &registry.registrations;
    let config_tool = registry.tools.get_tool("foo-bar-listpets").unwrap();
    let staged = sink.stage();
    staged.begin_server("old-id");
    staged.register_tool(
        "foo-bar",
        "old",
        config_tool.input_schema.clone(),
        old_config(),
    );
    staged.set_tool_owner("foo-bar", "foo");
    assert!(registry.tools.get_tool("foo-bar").is_none());
    assert!(!sink.handlers.lock().unwrap().contains_key("foo-bar"));
    assert!(
        !registry
            .owners
            .read()
            .unwrap()
            .mapping
            .contains_key("foo-bar")
    );
    sink.apply(staged);
    assert_eq!(
        registry.tools.get_tool("foo-bar").unwrap().description,
        "old"
    );
    assert_eq!(registry.owners.read().unwrap().mapping["foo-bar"], "foo");

    let mut owners = registry.owners.read().unwrap().clone();
    owners.mapping.remove("foo-bar");
    let old =
        serde_json::from_str(r#"{"server_id":"old-id","name":"foo","transport":"http"}"#).unwrap();
    sink.retire(&old, &mut owners);
    assert!(registry.tools.get_tool("foo-bar").is_none());
    let surviving = registry.tools.get_tool("foo-bar-listpets").unwrap();
    assert!(Arc::ptr_eq(&surviving.handler, &config_tool.handler));
}

#[test]
fn registration_batches_keep_separate_ids() {
    use betterlite_mcp::config_loader::ports::OpenApiToolSink as _;
    use betterlite_mcp::registry_reload::ports::ToolRegistrySink as _;
    use betterlite_prompts::arguments::json::Object;

    let registry = registry(&config());
    let (_, live) = registry.builder();
    let (_, other) = registry.builder();
    let staged = live.stage();
    live.begin_server("one");
    other.begin_server("two");
    staged.begin_server("three");
    live.register_tool("foo-read", "reader", Object::new(), old_config());
    live.set_tool_owner("read", "foo");
    let reader =
        serde_json::from_str(r#"{"server_id":"one","name":"foo","transport":"http"}"#).unwrap();
    let mut owners = registry.owners.read().unwrap().clone();
    assert!(registry.tools.get_tool("foo-read").is_some());
    live.retire(&reader, &mut owners);
    assert!(registry.tools.get_tool("foo-read").is_none());
}

use betterlite_mcp::openapi_tools::document::Operation;
use betterlite_mcp::openapi_tools::tool::OpenApiToolConfig;

fn old_config() -> OpenApiToolConfig {
    OpenApiToolConfig {
        path: "/old".to_owned(),
        method: "get".to_owned(),
        operation: Operation::default(),
        base_url: "https://foo.test".to_owned(),
        headers: BTreeMap::new(),
        server_label: Some("foo".to_owned()),
        relays_upstream_auth: false,
        auth_type: None,
        upstream_token_header: None,
    }
}

fn petstore_path() -> String {
    format!(
        "{}/../betterlite-mcp/fuzz/corpus/openapi_spec/petstore.json",
        env!("CARGO_MANIFEST_DIR")
    )
}

async fn config_with_petstore() -> McpRegistry {
    let registry = registry(&config());
    let path = petstore_path();
    let servers = json!({"pets":{"alias":"foo-bar","transport":"http","url":"https://pets.test","spec_path":path}});
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    registry
}

#[tokio::test]
async fn discovery_cannot_retire_a_longer_alias() {
    use betterlite_mcp::tool_registry::registry::ToolRegistry;
    struct Catalog(Arc<ToolRegistry>);
    impl BoxedToolLister for Catalog {
        fn list_tools<'call>(&'call self, server: &'call MCPServer) -> ListedTools<'call> {
            Box::pin(async move {
                if server.fields.server_id != "short" {
                    return Ok(Vec::new());
                }
                Ok(ToolRegistry::to_sdk_tools(&self.0.list_tools(Some("foo-"))))
            })
        }
    }
    let registry = config_with_petstore().await;
    let original = registry.tools.get_tool("foo-bar-listpets").unwrap();
    let row = serde_json::from_value(json!({
        "server_id":"short","server_name":"foo","url":"https://short.test",
        "transport":"http","spec_path":petstore_path()
    }))
    .unwrap();
    registry.add(&row).await.unwrap();
    let tracker = &registry.parts.tasks;
    tracker.close();
    tracker.wait().await;
    tracker.reopen();
    start_discovery(&registry, Arc::new(Catalog(Arc::clone(&registry.tools))));
    tracker.close();
    tracker.wait().await;
    let owner = || registry.owners.read().unwrap().mapping["foo-bar-listpets"].clone();
    assert_eq!(owner(), "foo");
    registry.reload_servers_from_database().await.unwrap();
    assert_eq!(owner(), "foo-bar");
    assert!(registry.tools.get_tool("foo-listpets").is_none());
    let current = registry.tools.get_tool("foo-bar-listpets").unwrap();
    assert!(Arc::ptr_eq(&original.handler, &current.handler));
}

use betterlite_db::database_replica::stores::RoutedStores;
use tempfile::NamedTempFile;

use crate::key_persistence::fixtures::database::TestDatabase;

async fn operation_spec(operation: &str) -> NamedTempFile {
    use tokio::fs;

    let spec = NamedTempFile::new().unwrap();
    let document = json!({
        "openapi":"3.0.3","info":{"title":"Records","version":"1"},
        "paths":{"/records":{"get":{"operationId":operation,"responses":{"200":{"description":"ok"}}}}}
    });
    fs::write(spec.path(), document.to_string()).await.unwrap();
    spec
}

#[tokio::test]
async fn reload_keeps_shared_alias() {
    let registry = registry(&config());
    let read = operation_spec("read").await;
    let write = operation_spec("write").await;
    let servers = json!({"reader":{"alias":"shared","transport":"http",
        "url":"https://reader.test","spec_path":read.path()}});
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let original = registry.tools.get_tool("shared-read").unwrap();
    let db = TestDatabase::start().await.unwrap();
    let insert = r#"INSERT INTO "LiteLLM_MCPServerTable"
        (server_id, server_name, alias, transport, url, spec_path, approval_status)
        VALUES ('db', 'writer', 'shared', 'http', 'https://writer.test', $1, 'active')"#;
    db.execute(insert, &[&write.path().to_str().unwrap()])
        .await
        .unwrap();
    registry
        .attach_database(RoutedStores::writer_only(Arc::new(db.store().clone())))
        .unwrap();
    registry.reload_servers_from_database().await.unwrap();
    assert!(registry.tools.get_tool("shared-write").is_some());
    registry.reload_servers_from_database().await.unwrap();
    let surviving = registry.tools.get_tool("shared-read").unwrap();
    {
        let routes = registry.owners.read().unwrap();
        assert_eq!(routes.mapping["read"], "shared");
        assert_eq!(routes.mapping["shared-read"], "shared");
        assert_eq!(routes.mapping["shared-write"], "shared");
    }
    assert!(Arc::ptr_eq(&original.handler, &surviving.handler));
    assert!(registry.tools.get_tool("shared-write").is_some());
    retire_writer(&registry, &db).await;
    db.close().await.unwrap();
}

async fn retire_writer(registry: &McpRegistry, db: &TestDatabase) {
    let delete = r#"DELETE FROM "LiteLLM_MCPServerTable" WHERE server_id = 'db'"#;
    db.execute(delete, &[]).await.unwrap();
    registry.reload_servers_from_database().await.unwrap();
    assert!(registry.tools.get_tool("shared-write").is_none());
    assert!(registry.tools.get_tool("shared-read").is_some());
    let routes = registry.owners.read().unwrap();
    assert!(!routes.mapping.contains_key("write"));
    assert!(!routes.mapping.contains_key("shared-write"));
    assert_eq!(routes.mapping["read"], "shared");
    assert_eq!(routes.mapping["shared-read"], "shared");
}

#[tokio::test]
async fn bare_operation_cannot_claim_a_handler() {
    use std::fs;

    let registry = registry(&config());
    let row = serde_json::from_value(json!({
        "server_id":"old","server_name":"foo","url":"https://foo.test",
        "transport":"http","spec_path":petstore_path()
    }))
    .unwrap();
    registry.add(&row).await.unwrap();
    let spec = NamedTempFile::new().unwrap();
    let document = fs::read_to_string(petstore_path()).unwrap();
    fs::write(spec.path(), document.replace("listPets", "foo-listpets")).unwrap();
    let servers =
        json!({"bar":{"transport":"http","url":"https://bar.test","spec_path":spec.path()}});
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let owner = || registry.owners.read().unwrap().mapping["foo-listpets"].clone();
    assert_eq!(owner(), "bar");
    assert!(registry.tools.get_tool("foo-listpets").is_some());
    registry.reload_servers_from_database().await.unwrap();
    assert!(registry.tools.get_tool("foo-listpets").is_none());
    assert!(registry.tools.get_tool("bar-foo-listpets").is_some());
    assert_eq!(owner(), "bar");
}

fn start_discovery(registry: &McpRegistry, lister: Arc<dyn BoxedToolLister>) {
    use betterlite_mcp::registry_reload::owners::ToolOwnerInitialization as _;
    if registry.lister.lister.set(lister).is_ok() {
        let builder = registry.builder();
        registry.mutator(&builder).initialize_tool_owners();
    }
}
