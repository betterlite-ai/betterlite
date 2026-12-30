use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::ptr;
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
use betterlite_mcp::config_loader::ports::{OpenApiToolSink, ServerDefinitionCaches};
use betterlite_mcp::dcr_hydration::{DcrClientStore, StoreReadError};
use betterlite_mcp::discovery_slots::DiscoverySlots;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::oauth_discovery::fetch::{FetchError, FetchedDocument, MetadataFetcher};
use betterlite_mcp::oauth_metadata_cache::OAuthMetadataCache;
use betterlite_mcp::openapi_tools::tool::{OpenApiTool, OpenApiToolConfig};
use betterlite_mcp::openapi_tools::transport::{OpenApiTransport, ProxiedTransport};
use betterlite_mcp::registry::servers::ServerRegistry;
use betterlite_mcp::registry_reload::cleanup::ConfigOrigin;
use betterlite_mcp::registry_reload::ports::{
    CacheInvalidator, ServerRows, ServerTools, SharedRegistrations, SharedToolOwners, StagedTools,
    ToolChange, ToolListError, ToolLister, ToolRegistrySink,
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

use super::ConfigLoad;

pub type McpSlots = DiscoverySlots<HttpMetadataFetcher, TokioClock>;
// startup opens the database after the registry exists, so the database readers share this slot and the lifespan fills it once
pub type DatabaseSlot = Arc<OnceCell<RoutedStores>>;
type ListingResult = Result<Vec<McpTool>, ToolListError<ListingError>>;
pub type ListedTools<'call> = Pin<Box<dyn Future<Output = ListingResult> + Send + 'call>>;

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

impl ServerDefinitionCaches for ConfigLoad<'_> {
    type Revision = ConfigOrigin;

    fn revision(&self, server_id: &str) -> Option<Arc<ConfigOrigin>> {
        self.live.parts.sink.config_generation(server_id)
    }

    fn invalidate(&self, held: &ServerRegistry, server_id: &str) {
        self.live.parts.invalidator.invalidate_server(server_id);
        let mut pending = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(origin) = pending.origins.next() else {
            tracing::error!("Missing MCP configuration for {server_id}");
            return;
        };
        drop(pending);
        let sink = &self.live.parts.sink;
        let mut latest = sink.latest.lock().unwrap_or_else(PoisonError::into_inner);
        let id = server_id.to_owned();
        // The write this guard holds starts the ID's generation, and an older definition's handlers leave with it.
        let previous = latest.insert(id.clone(), Arc::clone(&origin));
        if previous.is_some_and(|prior| prior != origin) {
            sink.publish_tools(ToolChange::RetireConfig(id.clone()), &self.live.owners);
        }
        drop(latest);
        // Completed specs and the routes this definition moves go live before its own fetch.
        self.publish(held, None);
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        batch.accepted.push((id.clone(), Arc::clone(&origin)));
        batch.staged.push((id, ServerTools::new(), origin));
    }
}

pub(super) fn prime_accepted(load: &ConfigLoad<'_>, held: &ServerRegistry) {
    let batch = load.batch.lock().unwrap_or_else(PoisonError::into_inner);
    let served = held.get_registry();
    for (id, origin) in &batch.accepted {
        if load.is_current(id, origin)
            && let Some(server) = origin.installed(held, id)
            && served.iter().any(|live| ptr::addr_eq(*live, server))
        {
            drop(load.live.slots.prime_one(server));
        }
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
    pub registrations: SharedRegistrations,
    pub latest: Mutex<BTreeMap<String, Arc<ConfigOrigin>>>,
    pub tools: Arc<ToolRegistry>,
    pub transport: Arc<ProxiedTransport>,
}

impl OpenApiToolSink for ConfigLoad<'_> {
    fn register_tool(
        &self,
        name: &str,
        description: &str,
        input_schema: Object,
        config: OpenApiToolConfig,
    ) {
        let sink = &self.live.parts.sink;
        let tool = sink.prepare(name, description, input_schema, config);
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((id, entry, origin)) = batch.staged.last_mut() else {
            tracing::error!("MCP configuration supplied an operation without a server definition");
            return;
        };
        entry.insert(name.to_owned(), tool);
        let latest = sink.latest.lock().unwrap_or_else(PoisonError::into_inner);
        // The spec so far replaces the ID's handlers as each one registers, unless a later write of the ID took over.
        if latest
            .get(id.as_str())
            .is_some_and(|current| Arc::ptr_eq(current, origin))
        {
            let staged = StagedTools::from([(id.clone(), entry.clone())]);
            sink.publish_tools(ToolChange::Stage(staged), &self.live.owners);
        }
        drop(latest);
    }

    // Publication resolves both spellings, and the registry initializes owners after the load.
    fn set_tool_owner(&self, _: &str, _: &str) {}
    fn rebuild_tool_name_mapping(&self) {}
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

    fn registrations(&self) -> &SharedRegistrations {
        &self.registrations
    }

    fn publish_tools(&self, change: ToolChange, owners: &SharedToolOwners) {
        let store = &self.registrations;
        let mut registrations = store.lock().unwrap_or_else(PoisonError::into_inner);
        let mut held = owners.write().unwrap_or_else(PoisonError::into_inner);
        registrations.publish(change, &self.tools, &mut held);
    }

    fn config_generation(&self, server_id: &str) -> Option<Arc<ConfigOrigin>> {
        let latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        latest.get(server_id).map(Arc::clone)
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
