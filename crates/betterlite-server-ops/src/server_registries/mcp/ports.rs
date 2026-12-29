use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::filter::ServerFilter;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp::table_access::user_tables::db_find_dcr_client_blob;
use betterlite_db::mcp::table_access::{McpRows, db_find_mcp_server_rows, readable_mcp_servers};
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::config_loader::ports::{
    InstructionsCache, OpenApiToolSink, ServerDefinitionCaches,
};
use betterlite_mcp::dcr_hydration::{DcrClientStore, StoreReadError};
use betterlite_mcp::discovery_slots::DiscoverySlots;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::oauth_discovery::fetch::{FetchError, FetchedDocument, MetadataFetcher};
use betterlite_mcp::oauth_metadata_cache::OAuthMetadataCache;
use betterlite_mcp::openapi_tools::tool::{OpenApiTool, OpenApiToolConfig};
use betterlite_mcp::openapi_tools::transport::{OpenApiTransport, ProxiedTransport};
use betterlite_mcp::registry::servers::{ServerRegistry, SharedRegistry};
use betterlite_mcp::registry_reload::cleanup::{Registrations, server_names};
use betterlite_mcp::registry_reload::ports::{
    CacheInvalidator, ServerRows, ServerTools, SharedToolOwners, StagedTools, ToolChange,
    ToolListError, ToolLister, ToolRegistrySink,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::handler::LocalTool;
use betterlite_mcp::tool_registry::openapi_handler::OpenApiToolHandler;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_prompts::arguments::json::Object;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::tool_listing::error::ListingError;
use betterlite_server_mcp::mcp::upstream_discovery::Lists;
use http::StatusCode;
use tokio::sync::OnceCell;
use tokio::time;
use tokio_util::task::TaskTracker;

pub type McpSlots = DiscoverySlots<HttpMetadataFetcher, TokioClock>;
// startup opens the database after the registry exists, so the database readers share this slot and the lifespan fills it once
pub type DatabaseSlot = Arc<OnceCell<RoutedStores>>;
type ListingResult = Result<Vec<McpTool>, ToolListError<ListingError>>;
pub type ListedTools<'call> = Pin<Box<dyn Future<Output = ListingResult> + Send + 'call>>;

// reload_servers_from_database reads every loadable row; a proxy without a database has none
pub struct DbServerRows {
    pub db: DatabaseSlot,
    pub cipher: Arc<DbCipher>,
}

impl ServerRows for DbServerRows {
    async fn find_active(&self) -> Result<Vec<McpServerTable>, McpTableError> {
        let Some(stores) = self.db.get() else {
            return Ok(Vec::new());
        };
        let table = McpTableStore::new(Some(stores.client()), redis_config_change_publisher(None))?;
        let mut rows = db_find_mcp_server_rows(&table, Some(ServerFilter::Loadable)).await?;
        // The MCP migration left mcp_access_groups nullable. Prisma reads a null scalar list as empty.
        for row in &mut rows {
            if let JsonData::Object(fields) = row
                && let Some(groups @ JsonData::Null) = fields.get_mut("mcp_access_groups")
            {
                *groups = JsonData::Array(Vec::new());
            }
        }
        readable_mcp_servers(McpRows::Registry(rows), &self.cipher)
    }
}

// _invalidate_server_definition_caches: the three discovery lists and the OAuth metadata cache
pub struct DiscoveryInvalidator {
    pub(super) batch: Arc<Mutex<StagedTools>>,
    pub(super) lists: Arc<Lists>,
    pub(super) oauth_metadata: OAuthMetadataCache,
}

impl CacheInvalidator for DiscoveryInvalidator {
    fn invalidate_server(&self, server_id: &str) {
        self.lists.invalidate(server_id);
        self.oauth_metadata.invalidate(server_id);
    }
}

impl ServerDefinitionCaches for DiscoveryInvalidator {
    fn invalidate(&self, server_id: &str) {
        self.invalidate_server(server_id);
        // ConfigLoader announces each definition here before sending its operations in order.
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        batch.shift_remove(server_id);
        batch.insert(server_id.to_owned(), ServerTools::default());
    }
}

#[derive(Clone)]
pub struct HttpMetadataFetcher {
    pub client: Arc<ProxiedClient>,
}

impl MetadataFetcher for HttpMetadataFetcher {
    async fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout: Duration,
    ) -> Result<FetchedDocument, FetchError> {
        let mut request = self.client.client.get(url);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let built = request.build().map_err(|error| FetchError {
            message: error.to_string(),
        })?;
        let answered = time::timeout(
            timeout,
            self.client
                .execute_buffered(built, self.client.limits.body_bytes),
        )
        .await
        .map_err(|_elapsed| FetchError {
            message: format!("the metadata request to {url} timed out"),
        })?
        .map_err(|error| FetchError {
            message: error.to_string(),
        })?;
        let status = StatusCode::from_u16(answered.status).map_err(|error| FetchError {
            message: error.to_string(),
        })?;
        Ok(FetchedDocument {
            status,
            headers: answered.headers,
            body: answered.body,
        })
    }
}

// the registry's OpenAPI tools call out through the shared proxied client, and their owners land in the one tool name map
#[derive(Clone)]
pub struct RegistryToolSink {
    pub(super) registrations: Arc<Mutex<Registrations>>,
    pub(super) batch: Arc<Mutex<StagedTools>>,
    pub(super) servers: SharedRegistry,
    pub(super) policy: PrefixPolicy,
    pub(super) tasks: TaskTracker,
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) owners: SharedToolOwners,
    pub(super) transport: Arc<ProxiedTransport>,
}

impl OpenApiToolSink for RegistryToolSink {
    fn register_tool(
        &self,
        name: &str,
        description: &str,
        input_schema: Object,
        config: OpenApiToolConfig,
    ) {
        let tool = self.prepare(name, description, input_schema, config);
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, entry)) = batch.last_mut() {
            entry.tools.insert(name.to_owned(), tool);
        }
    }

    fn set_tool_owner(&self, tool_name: &str, _server_prefix: &str) {
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, entry)) = batch.last_mut() {
            entry.routes.insert(tool_name.to_owned());
        }
    }

    fn rebuild_tool_name_mapping(&self) {
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        let specs = mem::take(&mut *batch);
        drop(batch);
        if let Ok(live) = self.servers.try_read() {
            self.publish_config(&live, specs);
        } else {
            let sink = self.clone();
            self.tasks.spawn(async move {
                let live = sink.servers.read().await;
                sink.publish_config(&live, specs);
            });
        }
    }
}

impl RegistryToolSink {
    fn publish_config(&self, live: &ServerRegistry, specs: StagedTools) {
        self.publish_tools(
            ToolChange::Configure(specs, server_names(live, &self.policy)),
            &self.owners,
        );
    }
}

impl ToolRegistrySink for RegistryToolSink {
    fn prepare(
        &self,
        name: &str,
        description: &str,
        input_schema: Object,
        config: OpenApiToolConfig,
    ) -> Arc<LocalTool> {
        let transport: Arc<dyn OpenApiTransport> = Arc::<ProxiedTransport>::clone(&self.transport);
        let handler = OpenApiToolHandler {
            tool: OpenApiTool::new(config),
            transport,
        };
        Arc::new(LocalTool {
            name: name.to_owned(),
            description: description.to_owned(),
            input_schema,
            handler: Arc::new(handler),
        })
    }

    fn revision(&self) -> Arc<()> {
        let held = self
            .registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&held.revision)
    }

    fn publish_tools(&self, change: ToolChange, owners: &SharedToolOwners) {
        let mut registrations = self
            .registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut held = owners.write().unwrap_or_else(PoisonError::into_inner);
        registrations.publish(change, &self.tools, &mut held);
    }
}

pub struct DbClientStore {
    pub db: DatabaseSlot,
}

impl DcrClientStore for DbClientStore {
    type Error = McpTableError;

    async fn client_credentials(
        &self,
        server_id: &str,
    ) -> Result<Option<JsonValue>, StoreReadError<McpTableError>> {
        let Some(stores) = self.db.get() else {
            return Ok(None);
        };
        db_find_dcr_client_blob(stores.read_target(), server_id)
            .await
            .map_err(|source| StoreReadError::Read { source })
    }
}

// B8620's HealthService owns the instructions; until it installs itself nothing is cached, so a clear has nothing to drop
#[derive(Default)]
pub struct InstructionsCacheCell {
    pub cache: OnceCell<Arc<dyn InstructionsCache>>,
}

impl InstructionsCache for InstructionsCacheCell {
    fn clear(&self) {
        if let Some(cache) = self.cache.get() {
            cache.clear();
        }
    }
}

// ToolLister's future is not object safe, so the session-backed lister installs itself in this boxed form
pub trait BoxedToolLister: Send + Sync {
    fn list_tools<'call>(&'call self, server: &'call MCPServer) -> ListedTools<'call>;
}

// the upstream session clients that list tools are built after the registry, so they install themselves here once
#[derive(Default)]
pub struct ToolListerCell {
    pub lister: OnceCell<Arc<dyn BoxedToolLister>>,
}

impl ToolLister for ToolListerCell {
    type Cause = ListingError;
    async fn list_tools(&self, server: &MCPServer) -> ListingResult {
        let Some(lister) = self.lister.get() else {
            return Err(ToolListError::Failed(
                "no MCP tool lister is installed yet".to_owned(),
            ));
        };
        lister.list_tools(server).await
    }
}
