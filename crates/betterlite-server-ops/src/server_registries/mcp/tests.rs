#![cfg(test)]

use crate::key_persistence::fixtures::database::TestDatabase;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock, ToolCallResult};
use betterlite_mcp::openapi_tools::output::OpenApiToolOutput;
use betterlite_mcp::openapi_tools::request_headers::OpenApiCallContext;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::registry::tool_owner::ToolOwnerLookups as _;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_mcp::wire_compat::tool_outcome::{TextResult, ToolOutcome, WireCompat};
use betterlite_prompts::arguments::json::Object;
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use betterlite_server_mcp::mcp::ops_auth::byok::{ByokChecks, DatabaseRead};
use betterlite_server_mcp::mcp::ops_execution::{
    execute::Operations,
    guardrails::AllowAll,
    local::{LocalCall, LocalToolError, LocalTools},
    logging::ToolCallLog,
    managed::NoManagedTools,
    route::RegistryRouting,
    types::{Call, RequestData},
    virtual_dispatch::{
        VirtualCall, VirtualLogging, VirtualLoggingRequest, VirtualProxyCall, VirtualToolCall,
        VirtualTools, dispatch_virtual_mcp_tool,
    },
    warm_up::NoWarmUp,
};
use betterlite_server_mcp::mcp::search_handlers::{
    error::SearchHandlerError,
    types::{AgentSearchRequest, McpToolSearchRequest, SkillSearchRequest},
};
use betterlite_server_mcp::mcp::tool_precheck::checks::KeyTeamToolAccess;
use chrono::Utc;
use std::convert::Infallible;
use std::slice;
use tempfile::TempDir;
use tokio::fs;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode as AxumStatus;
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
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
use tokio::sync::{Notify, OnceCell};
use tokio::task::JoinSet;
use tokio::time::timeout;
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
    let registry = registry(&config());
    let instructions = Arc::new(CountingInstructions::default());
    let installed: Arc<dyn InstructionsCache> = Arc::<CountingInstructions>::clone(&instructions);
    assert!(registry.instructions.cache.set(installed).is_ok());
    let servers = serde_json::from_str(
        r#"{"github":{"url":"https://mcp.example.com/mcp","transport":"http"}}"#,
    )
    .unwrap();
    let aliases = serde_json::from_str(r#"{"gh":"github"}"#).unwrap();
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
    let registry = registry(&config());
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
    let registry = registry(&config());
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
    let registry = registry(&config());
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
    let registry = registry(&config());
    let server: MCPServer = serde_json::from_str(
        r#"{"server_id":"srv-1","name":"docs","transport":"http","url":"https://mcp.test"}"#,
    )
    .unwrap();
    let missing = registry.lister.list_tools(&server).await.unwrap_err();
    assert!(matches!(missing, ToolListError::Failed(_)), "{missing}");
    let installed: Arc<dyn BoxedToolLister> = Arc::new(Count::default());
    assert!(registry.lister.lister.set(installed).is_ok());
    let tools = registry.lister.list_tools(&server).await.unwrap();
    assert!(tools.is_empty());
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
    let registry = registry(&config());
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
    let registry = registry(&config());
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
    let registry = registry(&config());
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
    let config_servers = serde_json::from_str(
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

#[tokio::test]
async fn discovery_drains_after_removal() {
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
    start_discovery(&registry, Arc::new(Count::default()));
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

#[derive(Default)]
struct Count(AtomicUsize);

impl BoxedToolLister for Count {
    fn list_tools<'call>(&'call self, _server: &'call MCPServer) -> ListedTools<'call> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[tokio::test]
async fn config_refresh_uses_installed_lister() {
    let registry = registry(&config());
    let count = Arc::new(Count::default());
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

fn start_discovery(registry: &McpRegistry, lister: Arc<dyn BoxedToolLister>) {
    use betterlite_mcp::registry_reload::owners::ToolOwnerInitialization as _;
    if registry.lister.lister.set(lister).is_ok() {
        let builder = registry.builder();
        registry.mutator(&builder).initialize_tool_owners();
    }
}

async fn db_registry() -> (TestDatabase, McpRegistry) {
    let database = TestDatabase::start().await.unwrap();
    let live = registry(&config());
    live.attach_database(RoutedStores::writer_only(Arc::new(
        database.store().clone(),
    )))
    .unwrap();
    (database, live)
}

async fn operation_spec(dir: &TempDir, operation: &str) -> String {
    let path = dir.path().join(format!("{operation}.json"));
    let spec = r#"{"paths":{"/tool":{"get":{"operationId":"OP"}}}}"#.replace("OP", operation);
    fs::write(&path, spec).await.unwrap();
    path.to_str().unwrap().to_owned()
}

async fn insert_server(database: &TestDatabase, id: &str, alias: &str, url: &str, spec: &str) {
    database
        .execute(
            r#"INSERT INTO "LiteLLM_MCPServerTable"
        (server_id, alias, url, spec_path, transport, approval_status)
        VALUES ($1, $2, $3, $4, 'http', 'active')"#,
            &[&id, &alias, &url, &spec],
        )
        .await
        .unwrap();
}

async fn delete_server(database: &TestDatabase, id: &str) {
    database
        .execute(
            r#"DELETE FROM "LiteLLM_MCPServerTable" WHERE server_id = $1"#,
            &[&id],
        )
        .await
        .unwrap();
}

async fn upstream(tasks: &mut JoinSet<()>, body: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let router = Router::new().route(
        "/tool",
        get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async move { body }
        }),
    );
    tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{address}"), calls)
}

async fn invoke(live: &McpRegistry, name: &str) -> String {
    let tool = live.tools.get_tool(name).unwrap();
    let result = tool
        .handler
        .call(&Object::new(), &OpenApiCallContext::default())
        .await
        .unwrap();
    let OpenApiToolOutput::Text(text) = result else {
        panic!("expected text from {name}")
    };
    text
}

async fn assert_routes(live: &McpRegistry, id: &str, prefix: &str, bare: &str) {
    let held = live.servers.read().await;
    let owners = live.owners.read().unwrap();
    let full = format!("{prefix}-{bare}");
    assert!(owners.mapping.contains_key(bare));
    assert!(owners.mapping.contains_key(&full));
    let owner = |name: &str| {
        held.server_for_tool_name(name, &owners, &live.prefixes, &live.parts.stdio)
            .unwrap()
            .fields
            .server_id
            .as_str()
    };
    assert_eq!(owner(bare), id);
    assert_eq!(owner(&full), id);
}

fn assert_retired(live: &McpRegistry, prefix: &str, bare: &str) {
    let full = format!("{prefix}-{bare}");
    assert!(live.tools.get_tool(&full).is_none());
    let owners = live.owners.read().unwrap();
    assert!(!owners.mapping.contains_key(bare));
    assert!(!owners.mapping.contains_key(&full));
}

#[tokio::test]
async fn admin_reload_records_owner() {
    let (database, live) = db_registry().await;
    let dir = TempDir::new().unwrap();
    let mut tasks = JoinSet::new();
    let (writer, calls) = upstream(&mut tasks, "writer").await;
    let spec = operation_spec(&dir, "write").await;
    insert_server(&database, "writer", "docs", &writer, &spec).await;
    live.reload().await.unwrap();
    assert!(!live.prefixes.short_prefix_enabled);
    let installed = live.tools.get_tool("docs-write").unwrap();
    let records = &live.parts.sink.registrations;
    let owned = Arc::clone(&records.lock().unwrap().database["writer"]["docs-write"]);
    assert!(Arc::ptr_eq(&installed.handler, &owned.handler));
    assert_routes(&live, "writer", "docs", "write").await;
    assert_eq!(invoke(&live, "docs-write").await, "writer");
    delete_server(&database, "writer").await;
    live.reload().await.unwrap();
    assert_retired(&live, "docs", "write");
    assert!(records.lock().unwrap().database.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
    database.close().await.unwrap();
}

struct LocalLister(Arc<ToolRegistry>);

impl BoxedToolLister for LocalLister {
    fn list_tools<'call>(&'call self, server: &'call MCPServer) -> ListedTools<'call> {
        Box::pin(async move {
            if server.fields.server_id == "archive-id" {
                return Ok(serde_json::from_str(r#"[{"name":"archive-foo-read"}]"#).unwrap());
            }
            let prefix = format!("{}-", server.fields.name);
            Ok(ToolRegistry::to_sdk_tools(
                &self.0.list_tools(Some(&prefix)),
            ))
        })
    }
}

async fn drain_reload(live: &McpRegistry) {
    live.reload().await.unwrap();
    live.parts.tasks.close();
    live.parts.tasks.wait().await;
    live.parts.tasks.reopen();
}

#[tokio::test]
async fn deleted_alias_is_reusable() {
    let (database, live) = db_registry().await;
    let dir = TempDir::new().unwrap();
    let mut tasks = JoinSet::new();
    let (reader, _) = upstream(&mut tasks, "reader").await;
    let (writer, calls) = upstream(&mut tasks, "writer").await;
    let (third, _) = upstream(&mut tasks, "third").await;
    let read = operation_spec(&dir, "read").await;
    let rows = serde_json::from_str(&format!(r#"{{
        "shared":{{"server_id":"reader","transport":"http","url":"{reader}","spec_path":"{read}"}},
        "vacant":{{"server_id":"empty","alias":"shared","transport":"http","url":"https://vacant.test","spec_path":""}},
        "writer":{{"server_id":"other","transport":"http","url":"https://other.test"}}
    }}"#)).unwrap();
    live.load_servers_from_config(&rows, None).await.unwrap();
    start_discovery(&live, Arc::new(LocalLister(Arc::clone(&live.tools))));
    let original = live.tools.get_tool("shared-read").unwrap();
    let write = operation_spec(&dir, "write").await;
    insert_server(&database, "writer", "shared", &writer, &write).await;
    drain_reload(&live).await;
    drain_reload(&live).await;
    assert_routes(&live, "writer", "shared", "write").await;
    assert_eq!(invoke(&live, "shared-write").await, "writer");
    assert_eq!(invoke(&live, "shared-read").await, "reader");
    delete_server(&database, "writer").await;
    remove_writer(&live).await;
    assert_retired(&live, "shared", "write");
    assert_routes(&live, "reader", "shared", "read").await;
    drain_reload(&live).await;
    let create = operation_spec(&dir, "create").await;
    insert_server(&database, "third", "shared", &third, &create).await;
    drain_reload(&live).await;
    assert_retired(&live, "shared", "write");
    let kept = live.tools.get_tool("shared-read").unwrap();
    assert!(Arc::ptr_eq(&original.handler, &kept.handler));
    assert_eq!(invoke(&live, "shared-read").await, "reader");
    assert_routes(&live, "third", "shared", "create").await;
    assert_eq!(invoke(&live, "shared-create").await, "third");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tasks.shutdown().await;
    database.close().await.unwrap();
}

async fn assert_server_name(live: &McpRegistry, id: &str, expected: &str) {
    let held = live.servers.read().await;
    let server = held.server_by_id(id, None).unwrap();
    assert_eq!(server.fields.name, expected);
    assert_eq!(server.fields.server_id, id);
}

#[tokio::test]
async fn config_survives_db_shadow() {
    let (database, live) = db_registry().await;
    let dir = TempDir::new().unwrap();
    let mut tasks = JoinSet::new();
    let (url, _) = upstream(&mut tasks, "original").await;
    let (backup, _) = upstream(&mut tasks, "backup").await;
    let read = operation_spec(&dir, "read").await;
    let search = operation_spec(&dir, "search").await;
    let servers = serde_json::from_str(&format!(r#"{{
        "backup":{{"server_id":"backup-id","alias":"docs","transport":"http","url":"{backup}","spec_path":"{read}"}},
        "docs":{{"server_id":"pinned","transport":"http","url":"{url}","spec_path":"{read}"}},
        "other":{{"server_id":"sibling","alias":"docs","transport":"http","url":"{url}","spec_path":"{search}"}}
    }}"#)).unwrap();
    live.load_servers_from_config(&servers, None).await.unwrap();
    let original = live.tools.get_tool("docs-read").unwrap();
    let write = operation_spec(&dir, "write").await;
    insert_server(&database, "pinned", "override", "https://api.test", &write).await;
    live.reload().await.unwrap();
    assert_server_name(&live, "pinned", "override").await;
    assert_routes(&live, "backup-id", "docs", "read").await;
    assert_eq!(invoke(&live, "docs-read").await, "backup");
    assert_routes(&live, "sibling", "docs", "search").await;
    assert_eq!(invoke(&live, "docs-search").await, "original");
    assert_routes(&live, "pinned", "override", "write").await;
    assert!(live.tools.get_tool("override-write").is_some());
    delete_server(&database, "pinned").await;
    live.reload().await.unwrap();
    assert_server_name(&live, "pinned", "docs").await;
    assert_routes(&live, "sibling", "docs", "search").await;
    let listed = live.tools.list_tools(Some("docs-read"));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "docs-read");
    assert!(Arc::ptr_eq(&original.handler, &listed[0].handler));
    assert_eq!(invoke(&live, "docs-read").await, "original");
    assert_routes(&live, "pinned", "docs", "read").await;
    assert_retired(&live, "override", "write");
    tasks.shutdown().await;
    database.close().await.unwrap();
}

async fn retire_secondary(database: &TestDatabase, live: &McpRegistry, missing: bool) {
    database
        .execute(
            r#"INSERT INTO "LiteLLM_MCPServerTable"
        (server_id, alias, server_name, url, transport, approval_status)
        VALUES ('departing', 'bar', 'foo', 'https://api.test', 'http', 'active')"#,
            &[],
        )
        .await
        .unwrap();
    live.reload().await.unwrap();
    {
        let mut owners = live.owners.write().unwrap();
        if missing {
            assert_eq!(owners.mapping.remove("foo-read").as_deref(), Some("foo"));
        }
        owners
            .mapping
            .insert("obsolete".to_owned(), "bar".to_owned())
    };
    delete_server(database, "departing").await;
    live.reload().await.unwrap();
    assert_routes(live, "foo-id", "foo", "read").await;
    let owners = live.owners.read().unwrap();
    assert_eq!(owners.mapping["archive-foo-read"], "archive");
    assert_eq!(owners.mapping["foo-read"], "foo");
    assert_eq!(owners.mapping["read"], "foo");
    assert_eq!(owners.mapping["remote"], "elsewhere");
    assert_eq!(owners.mapping["discovered"], "foo");
    assert!(!owners.mapping.contains_key("obsolete"));
}

#[tokio::test]
async fn surviving_route_precedence() {
    secondary_name_retirement().await;
    failed_first_spec_keeps_position().await;
    refreshed_exact_claim_beats_old_bare().await;
}

async fn secondary_name_retirement() {
    let (database, live) = db_registry().await;
    let dir = TempDir::new().unwrap();
    let mut tasks = JoinSet::new();
    let (url, calls) = upstream(&mut tasks, "foo response").await;
    let archive = operation_spec(&dir, "foo-read").await;
    let read = operation_spec(&dir, "read").await;
    let servers = serde_json::from_str(&format!(r#"{{
        "archive":{{"server_id":"archive-id","transport":"http","url":"https://archive.test","spec_path":"{archive}"}},
        "foo":{{"server_id":"foo-id","transport":"http","url":"{url}","spec_path":"{read}"}}
    }}"#)).unwrap();
    live.load_servers_from_config(&servers, None).await.unwrap();
    {
        let mut owners = live.owners.write().unwrap();
        owners
            .mapping
            .insert("remote".to_owned(), "elsewhere".to_owned());
        owners
            .mapping
            .insert("discovered".to_owned(), "foo".to_owned())
    };
    retire_secondary(&database, &live, false).await;
    virtual_read(&live).await;
    retire_secondary(&database, &live, true).await;
    virtual_read(&live).await;
    let remote = serde_json::from_str(
        r#"{"archive":{"server_id":"archive-id","transport":"http","url":"https://archive.test"}}"#,
    )
    .unwrap();
    live.load_servers_from_config(&remote, None).await.unwrap();
    start_discovery(&live, Arc::new(LocalLister(Arc::clone(&live.tools))));
    live.parts.tasks.close();
    live.parts.tasks.wait().await;
    assert_routes(&live, "foo-id", "foo", "read").await;
    virtual_read(&live).await;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    tasks.shutdown().await;
    database.close().await.unwrap();
}

struct CallPorts;
impl ToolCallLog for CallPorts {}

#[async_trait]
impl VirtualLogging for CallPorts {
    type Error = Infallible;
    async fn build(
        &self,
        _: VirtualLoggingRequest<'_>,
    ) -> Result<Box<dyn ToolCallLog>, Infallible> {
        Ok(Box::new(Self))
    }
}

#[async_trait]
impl KeyTeamToolAccess for CallPorts {
    type Error = Infallible;
    async fn is_tool_allowed_for_server(
        &self,
        tool_name: &str,
        server_id: &str,
        _: &UserAPIKeyAuth,
    ) -> Result<bool, Infallible> {
        Ok(tool_name == "read" && server_id == "foo-id")
    }
}

struct Local<'live>(&'live McpRegistry);

#[async_trait]
impl LocalTools for Local<'_> {
    fn exposes(&self, name: &str) -> bool {
        self.0.tools.get_tool(name).is_some()
    }
    async fn call(&self, request: LocalCall<'_>) -> Result<ToolOutcome, LocalToolError> {
        assert_eq!(request.server.unwrap().fields.server_id, "foo-id");
        let text = invoke(self.0, request.name).await;
        Ok(ToolOutcome::Text(TextResult { text }))
    }
}

struct Virtual<'call> {
    live: &'call McpRegistry,
    auth: &'call UserAPIKeyAuth,
    servers: ServerRegistry,
    empty: RequestData,
}

type Reply = Result<CallToolResult, SearchHandlerError>;

#[async_trait]
impl VirtualTools for Virtual<'_> {
    async fn proxy(&self, _: VirtualProxyCall<'_>) -> Reply {
        panic!("unexpected proxy")
    }
    async fn tool_search(&self, _: McpToolSearchRequest<'_>) -> Reply {
        panic!("unexpected search")
    }
    async fn agent_search(&self, _: AgentSearchRequest<'_>) -> Reply {
        panic!("unexpected agent")
    }
    async fn skill_search(&self, _: SkillSearchRequest<'_>) -> Reply {
        panic!("unexpected skill")
    }
    async fn tool_call(&self, request: VirtualToolCall<'_>) -> Reply {
        let owners = self.live.owners.read().unwrap().clone();
        let ops = Operations {
            routing: RegistryRouting {
                registry: &self.servers,
                owners: &owners,
                prefixes: &self.live.prefixes,
                stdio: &self.live.parts.stdio,
            },
            local: Local(self.live),
            managed: NoManagedTools,
            post: AllowAll,
            log: CallPorts,
            warm_up: NoWarmUp,
            byok: ByokChecks::<DatabaseRead<'_, McpTableStore<'_>>> {
                database: None,
                cache: &self.live.byok_credentials,
                proxy_base_url: "",
                root_path: "",
            },
            access: &CallPorts,
            hooks: None,
            request_logger: None,
            header_context: &HeaderSanitizeContext {
                upstream_credential_names: &[],
                identity_header_names: &[],
                custom_key_header_name: None,
                client_side_auth_header_name: "x-mcp-auth",
            },
        };
        let call = self.local_call(request.tool_name);
        let ToolCallResult::Complete(result) = Box::pin(ops.execute_mcp_tool(call)).await.unwrap()
        else {
            panic!("expected completion")
        };
        Ok(result)
    }
}

impl Virtual<'_> {
    fn local_call<'call>(&'call self, name: &'call str) -> Call<'call> {
        let foo = self.servers.server_by_id("foo-id", None).unwrap();
        Call {
            name,
            arguments: &self.empty,
            allowed_servers: slice::from_ref(foo),
            requested_server_id: None,
            auth: Some(self.auth),
            mcp_auth_header: None,
            server_auth_headers: None,
            oauth2_headers: None,
            raw_headers: &[],
            client_ip: None,
            root_path: "",
            scalar_root_path: "",
            guardrail_context: None,
            request_data: &self.empty,
            wire_compat: WireCompat::Legacy,
            start_time: Utc::now().fixed_offset(),
        }
    }
}

async fn virtual_read(live: &McpRegistry) {
    let fields = serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"grant","mcp_servers":["foo-id"],"mcp_tool_search_enabled":true}}"#).unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let servers = snapshot(live).await;
    let tools = Virtual {
        live,
        auth: &auth,
        servers,
        empty: RequestData::new(),
    };
    let arguments = serde_json::from_str(r#"{"tool_name":"foo-read","arguments":{}}"#).unwrap();
    let call = VirtualCall {
        name: "mcp_tool_call",
        arguments: Some(&arguments),
        auth: Some(&auth),
        raw_headers: &[],
        client_ip: None,
        mcp_proxy_mode: false,
        start_time: Utc::now().fixed_offset(),
    };
    let answer = Box::pin(dispatch_virtual_mcp_tool(&tools, &CallPorts, call))
        .await
        .unwrap()
        .unwrap();
    assert!(!answer.is_error);
    assert!(
        matches!(answer.content.as_slice(), [ContentBlock::Text(block)] if block.text == "foo response")
    );
}

async fn snapshot(live: &McpRegistry) -> ServerRegistry {
    let all = live
        .servers
        .read()
        .await
        .get_registry()
        .into_iter()
        .cloned()
        .collect();
    ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        all,
        Vec::new(),
    )
}

async fn remove_writer(live: &McpRegistry) {
    let deleted = DeletedServer {
        server_id: "writer".to_owned(),
        server_name: None,
    };
    live.remove(&deleted).await.unwrap();
}

#[tokio::test]
async fn removal_keeps_longer_name() {
    let live = registry(&config());
    let dir = TempDir::new().unwrap();
    let reader = operation_spec(&dir, "reader").await;
    let servers = serde_json::from_str(&format!(
        r#"{{"shared":{{"server_id":"long","transport":"http","url":"https://api.test","spec_path":"{reader}"}}}}"#
    )).unwrap();
    live.load_servers_from_config(&servers, None).await.unwrap();
    let original = live.tools.get_tool("shared-reader").unwrap();
    let mut row = server_row("https://writer.test");
    row.server_id = "writer".to_owned();
    row.alias = Some("shared".to_owned());
    row.spec_path = Some(operation_spec(&dir, "read").await);
    live.add(&row).await.unwrap();
    assert!(live.tools.get_tool("shared-read").is_some());
    assert_routes(&live, "writer", "shared", "read").await;
    remove_writer(&live).await;
    assert_retired(&live, "shared", "read");
    let kept = live.tools.get_tool("shared-reader").unwrap();
    assert!(Arc::ptr_eq(&original.handler, &kept.handler));
    assert_routes(&live, "long", "shared", "reader").await;
}

include!("tests/config_load.rs");
