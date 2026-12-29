use std::collections::BTreeMap;
use std::future::Future;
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
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::registry_reload::ports::{
    CacheInvalidator, ServerRows, SharedToolOwners, ToolListError, ToolLister,
    ToolRegistrySink as ToolPrefixSink,
};
use betterlite_mcp::server_record::MCPServer;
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

pub type McpSlots = DiscoverySlots<HttpMetadataFetcher, TokioClock>;
// startup opens the database after the registry exists, so the database readers share this slot and the lifespan fills it once
pub type DatabaseSlot = Arc<OnceCell<RoutedStores>>;
pub type ListedTools<'call> =
    Pin<Box<dyn Future<Output = Result<Vec<McpTool>, ToolListError<ListingError>>> + Send + 'call>>;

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
    pub lists: Arc<Lists>,
    pub oauth_metadata: OAuthMetadataCache,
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

pub struct RegistryToolSink {
    pub tools: Arc<ToolRegistry>,
    pub owners: SharedToolOwners,
    pub transport: Arc<ProxiedTransport>,
}

// A registration batch owns only names it installs. Discovery updates the live routes separately.
pub struct Registrations {
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) owners: SharedToolOwners,
    pub(super) transport: Arc<ProxiedTransport>,
    pub(super) handlers: Mutex<BTreeMap<String, String>>,
}

impl OpenApiToolSink for Registrations {
    fn register_tool(
        &self,
        name: &str,
        description: &str,
        input_schema: Object,
        config: OpenApiToolConfig,
    ) {
        let mut handlers = self.handlers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(label) = &config.server_label {
            handlers.insert(name.to_owned(), label.clone());
        }
        let transport: Arc<dyn OpenApiTransport> = Arc::<ProxiedTransport>::clone(&self.transport);
        let handler = OpenApiToolHandler {
            tool: OpenApiTool::new(config),
            transport,
        };
        self.tools
            .register_tool(name, description, input_schema, Arc::new(handler));
    }

    fn set_tool_owner(&self, tool_name: &str, server_prefix: &str) {
        let mut owners = self.owners.write().unwrap_or_else(PoisonError::into_inner);
        owners
            .mapping
            .insert(tool_name.to_owned(), server_prefix.to_owned());
    }

    // McpRegistry runs initialize_tool_owners once the config load returns, since that pass needs the mutator
    fn rebuild_tool_name_mapping(&self) {}
}

impl ToolPrefixSink for Registrations {
    fn stage(&self) -> Self {
        Self {
            tools: Arc::default(),
            owners: Arc::default(),
            transport: Arc::clone(&self.transport),
            handlers: Mutex::default(),
        }
    }

    fn apply(&self, staged: Self) {
        let mut owners = self.owners.write().unwrap_or_else(PoisonError::into_inner);
        let mut handlers = self.handlers.lock().unwrap_or_else(PoisonError::into_inner);
        for tool in staged.tools.list_tools(None) {
            install(&self.tools, tool);
        }
        let origins = staged.handlers;
        handlers.extend(origins.into_inner().unwrap_or_else(PoisonError::into_inner));
        let batch = staged.owners.read().unwrap_or_else(PoisonError::into_inner);
        owners.mapping.extend(batch.mapping.clone());
    }

    fn unregister_prefix(&self, prefix: &str, owner: &str, keep: &mut ToolOwners) {
        let mut handlers = self.handlers.lock().unwrap_or_else(PoisonError::into_inner);
        let registry = &self.tools;
        let (retired, remaining): (Vec<_>, Vec<_>) = registry
            .list_tools(Some(prefix))
            .into_iter()
            .partition(|tool| handlers.get(&tool.name).is_some_and(|id| id == owner));
        for tool in retired {
            handlers.remove(&tool.name);
            let _removed = registry.unregister_tools_with_prefix(&tool.name);
        }
        // A retired tool's entire name may itself prefix a live handler.
        for tool in remaining {
            if let Some(label) = handlers.get(&tool.name) {
                keep.mapping
                    .entry(tool.name.clone())
                    .or_insert_with(|| label.clone());
            }
            if registry.get_tool(&tool.name).is_none() {
                install(registry, tool);
            }
        }
    }
}

fn install(registry: &ToolRegistry, tool: LocalTool) {
    registry.register_tool(
        &tool.name,
        &tool.description,
        tool.input_schema,
        tool.handler,
    );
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
    async fn list_tools(
        &self,
        server: &MCPServer,
    ) -> Result<Vec<McpTool>, ToolListError<ListingError>> {
        let Some(lister) = self.lister.get() else {
            return Err(ToolListError::Failed(
                "no MCP tool lister is installed yet".to_owned(),
            ));
        };
        lister.list_tools(server).await
    }
}
