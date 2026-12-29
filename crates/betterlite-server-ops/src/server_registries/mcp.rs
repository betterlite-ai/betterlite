mod admin;
pub mod error;
pub mod parts;
pub mod ports;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::mcp_env_values::StdioPolicy as ConfigStdioPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_mcp::config_loader::config::McpServerConfig;
use betterlite_mcp::config_loader::loader::ConfigLoader;
use betterlite_mcp::credential_contracts::byok_cache::{
    BYOK_CREDENTIAL_CACHE_MAX_SIZE, BYOK_CREDENTIAL_CACHE_TTL_SECS, ByokCredentialCache,
    SystemClock,
};
use betterlite_mcp::dcr_hydration::DcrHydration;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::discovery_slots::settings::DiscoverySettings;
use betterlite_mcp::oauth_metadata_cache::OAuthMetadataCache;
use betterlite_mcp::openapi_tools::transport::ProxiedTransport;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_reload::RegistryMutator;
use betterlite_mcp::registry_reload::cleanup::ToolRoutingCleanup as _;
use betterlite_mcp::registry_reload::owners::ToolOwnerInitialization as _;
use betterlite_mcp::registry_reload::ports::{
    CacheInvalidator, SharedToolOwners, ToolRegistrySink as _,
};
use betterlite_mcp::server_build::ServerBuilder;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_server_mcp::mcp::upstream_discovery::Lists;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use self::error::McpRegistryError;
use self::parts::{Collaborators, collaborators, prefix_policy, readers};
use self::ports::{
    DbClientStore, DbServerRows, DiscoveryInvalidator, HttpMetadataFetcher, InstructionsCacheCell,
    McpSlots, ToolListerCell,
};

type Routes = BTreeMap<String, String>;
type Handlers = BTreeMap<String, (String, Routes)>;

#[derive(Default)]
struct Registration {
    server_id: String,
    tool: String,
}

#[derive(Clone)]
pub struct Registrations {
    tools: Arc<ToolRegistry>,
    owners: SharedToolOwners,
    transport: Arc<ProxiedTransport>,
    handlers: Arc<Mutex<Handlers>>,
    current: Arc<Mutex<Registration>>,
    caches: DiscoveryInvalidator,
}

// Config loads and admin writes invalidate each server immediately before installing its spec.
impl CacheInvalidator for Registrations {
    fn invalidate_server(&self, server_id: &str) {
        self.begin_server(server_id);
        self.caches.invalidate_server(server_id);
    }
}

type McpBuilder<'registry> =
    ServerBuilder<'registry, DbCipher, HttpMetadataFetcher, ConfigStdioPolicy, McpSlots>;
type McpMutator<'registry> = RegistryMutator<
    'registry,
    DbCipher,
    HttpMetadataFetcher,
    ConfigStdioPolicy,
    McpSlots,
    TokioClock,
    DbServerRows,
    DcrHydration<DbClientStore>,
    ToolListerCell,
    Registrations,
    InstructionsCacheCell,
    Registrations,
    SystemResolver,
>;

pub struct McpRegistryInputs<'inputs, L> {
    pub config: &'inputs Config,
    pub db: Option<RoutedStores>,
    pub http: Arc<ProxiedClient>,
    pub environment: &'inputs L,
    pub tasks: TaskTracker,
}

// LiteLLM's global_mcp_server_manager and global_mcp_tool_registry: one value per process, every reader holds this Arc
pub struct McpRegistry {
    pub servers: SharedRegistry,
    // Access group routes mount synchronously after a database reload can already have shadowed a config id.
    pub config_servers: RwLock<BTreeMap<String, MCPServer>>,
    pub tools: Arc<ToolRegistry>,
    pub owners: SharedToolOwners,
    pub oauth_metadata: OAuthMetadataCache,
    pub byok_credentials: Arc<ByokCredentialCache>,
    pub lists: Arc<Lists>,
    pub instructions: Arc<InstructionsCacheCell>,
    pub lister: Arc<ToolListerCell>,
    pub slots: Arc<McpSlots>,
    pub prefixes: PrefixPolicy,
    pub parts: Collaborators,
    pub registrations: Registrations,
}

impl McpRegistry {
    pub fn new<L>(inputs: McpRegistryInputs<'_, L>) -> Result<Self, McpRegistryError>
    where
        L: EnvironmentLookup,
    {
        let discovery = DiscoverySettings::from_lookup(inputs.environment)?;
        let fetcher = HttpMetadataFetcher {
            client: Arc::clone(&inputs.http),
        };
        let held = readers(inputs.config, &fetcher, &discovery, &inputs.tasks)?;
        let prefixes = prefix_policy(inputs.config);
        let parts = collaborators(inputs, fetcher, discovery, &held);
        Ok(Self {
            servers: held.servers,
            config_servers: RwLock::default(),
            tools: held.tools,
            owners: held.owners,
            registrations: Registrations {
                tools: Arc::clone(&parts.sink.tools),
                owners: Arc::clone(&parts.sink.owners),
                transport: Arc::clone(&parts.sink.transport),
                handlers: Arc::default(),
                current: Arc::default(),
                caches: parts.invalidator.clone(),
            },
            oauth_metadata: held.oauth_metadata,
            byok_credentials: Arc::new(ByokCredentialCache {
                max_size: BYOK_CREDENTIAL_CACHE_MAX_SIZE,
                ttl: Duration::from_secs(BYOK_CREDENTIAL_CACHE_TTL_SECS),
                clock: Box::new(SystemClock),
                entries: Mutex::default(),
            }),
            lists: held.lists,
            instructions: Arc::new(InstructionsCacheCell::default()),
            lister: Arc::new(ToolListerCell::default()),
            slots: held.slots,
            prefixes,
            parts,
        })
    }

    // startup opens the database after the config load, then hands its store to the registry once
    pub fn attach_database(&self, stores: RoutedStores) -> Result<(), McpRegistryError> {
        self.parts
            .database
            .set(stores)
            .map_err(|_already| McpRegistryError::AlreadyInstalled { cell: "database" })
    }

    // reload_servers_from_database, the startup sync and the periodic job's one entry point
    pub async fn reload_servers_from_database(&self) -> Result<(), McpRegistryError> {
        let builder = self.builder();
        self.mutator(&builder).reload_and_cleanup().await?;
        Ok(())
    }

    // _init_non_llm_configs' mcp_servers block: the mapping and litellm_settings.mcp_aliases as the config holds them
    pub async fn load_servers_from_config(
        &self,
        servers: &JsonValue,
        aliases: Option<&JsonValue>,
    ) -> Result<(), McpRegistryError> {
        let config: IndexMap<String, McpServerConfig> = serde_json::from_value(servers.clone())
            .map_err(|source| McpRegistryError::ServersShape { source })?;
        let mcp_aliases: Option<IndexMap<String, String>> =
            serde_json::from_value(aliases.cloned().unwrap_or(JsonValue::Null))
                .map_err(|source| McpRegistryError::AliasesShape { source })?;
        let builder = self.builder();
        let parts = &self.parts;
        let loader = ConfigLoader {
            builder: &builder.0,
            slots: &self.slots,
            registry: Arc::clone(&self.servers),
            dcr: &parts.dcr,
            tools: &builder.1,
            instructions: self.instructions.as_ref(),
            caches: &builder.1,
            spec_fetcher: &parts.spec_fetcher,
            client: parts.client.as_ref(),
            id_jag_gap: parts.id_jag_gap.as_deref(),
        };
        loader.load(&config, mcp_aliases.as_ref()).await?;
        self.snapshot_config_servers().await;
        // load_servers_from_config ends with initialize_tool_name_to_mcp_server_name_mapping
        if self.lister.lister.initialized() {
            self.mutator(&builder).initialize_tool_owners();
        }
        Ok(())
    }

    async fn snapshot_config_servers(&self) {
        let held = self.servers.read().await;
        let configured = held
            .get_registry()
            .into_iter()
            .filter(|server| held.is_config_declared_server(&server.fields.server_id))
            .map(|server| (server.fields.server_id.clone(), server.clone()))
            .collect();
        drop(held);
        *self
            .config_servers
            .write()
            .unwrap_or_else(PoisonError::into_inner) = configured;
    }

    fn builder(&self) -> (McpBuilder<'_>, Registrations) {
        let parts = &self.parts;
        let builder = ServerBuilder {
            decryptor: parts.cipher.as_ref(),
            env_cipher: parts.cipher.as_ref(),
            fetcher: &parts.fetcher,
            settings: &parts.discovery,
            stdio: &parts.stdio,
            slots: self.slots.as_ref(),
            prefixes: self.prefixes.clone(),
        };
        let registrations = Registrations {
            current: Arc::default(),
            ..self.registrations.clone()
        };
        (builder, registrations)
    }

    fn mutator<'registry>(
        &'registry self,
        builder: &'registry (McpBuilder<'registry>, Registrations),
    ) -> McpMutator<'registry> {
        let parts = &self.parts;
        RegistryMutator {
            builder: &builder.0,
            registry: Arc::clone(&self.servers),
            slots: Arc::clone(&self.slots),
            rows: &parts.rows,
            tools: &builder.1,
            owners: Arc::clone(&self.owners),
            instructions: self.instructions.as_ref(),
            caches: &builder.1,
            dcr: &parts.dcr,
            lister: Arc::clone(&self.lister),
            tasks: parts.tasks.clone(),
            spec_fetcher: &parts.spec_fetcher,
            client: parts.client.as_ref(),
            warned_shadowed: &parts.warned_shadowed,
            warned_capturing: &parts.warned_capturing,
        }
    }
}
