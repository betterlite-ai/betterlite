mod admin;
pub mod error;
pub mod parts;
pub mod ports;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;
use std::vec::IntoIter;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::mcp_env_values::StdioPolicy as ConfigStdioPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_mcp::config_loader::config::McpServerConfig;
use betterlite_mcp::config_loader::error::ConfigError;
use betterlite_mcp::config_loader::loader::ConfigLoader;
use betterlite_mcp::credential_contracts::byok_cache::{
    BYOK_CREDENTIAL_CACHE_MAX_SIZE, BYOK_CREDENTIAL_CACHE_TTL_SECS, ByokCredentialCache,
    SystemClock,
};
use betterlite_mcp::dcr_hydration::DcrHydration;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::discovery_slots::settings::DiscoverySettings;
use betterlite_mcp::oauth_metadata_cache::OAuthMetadataCache;
use betterlite_mcp::registry::servers::{ServerRegistry, SharedRegistry};
use betterlite_mcp::registry_reload::RegistryMutator;
use betterlite_mcp::registry_reload::cleanup::{
    ConfigOrigin, ToolRoutingCleanup as _, server_names,
};
use betterlite_mcp::registry_reload::owners::ToolOwnerInitialization as _;
use betterlite_mcp::registry_reload::ports::{
    ServerRows, ServerTools, SharedToolOwners, ToolChange, ToolRegistrySink as _,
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
    DbClientStore, DiscoveryInvalidator, HttpMetadataFetcher, InstructionsCacheCell, McpSlots,
    RegistryToolSink, ToolListerCell, prime_accepted,
};

type McpBuilder<'registry> =
    ServerBuilder<'registry, DbCipher, HttpMetadataFetcher, ConfigStdioPolicy, McpSlots>;
type McpMutator<'registry, Rows> = RegistryMutator<
    'registry,
    DbCipher,
    HttpMetadataFetcher,
    ConfigStdioPolicy,
    McpSlots,
    TokioClock,
    Rows,
    DcrHydration<DbClientStore>,
    ToolListerCell,
    RegistryToolSink,
    InstructionsCacheCell,
    DiscoveryInvalidator,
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
    // Tool publication can reconcile an older origin, but only installation owns the discovery slot.
    pub installs: Mutex<BTreeMap<String, Arc<ConfigOrigin>>>,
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
}

struct ConfigLoad<'load> {
    live: &'load McpRegistry,
    batch: Mutex<ConfigBatch>,
}

struct ConfigBatch {
    origins: IntoIter<Arc<ConfigOrigin>>,
    staged: Vec<(String, ServerTools, Arc<ConfigOrigin>)>,
    accepted: Vec<(String, Arc<ConfigOrigin>)>,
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
            installs: Mutex::default(),
            config_servers: RwLock::default(),
            tools: held.tools,
            owners: held.owners,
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
        self.mutator(&builder, &self.parts.rows)
            .reload_and_prune_owners()
            .await?;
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
        let origins = ConfigOrigin::from_config(&config, mcp_aliases.as_ref()).into_iter();
        let batch = Mutex::new(ConfigBatch {
            origins,
            staged: Vec::new(),
            accepted: Vec::new(),
        });
        let load = ConfigLoad { live: self, batch };
        let loader = ConfigLoader {
            builder: &builder,
            slots: &self.slots,
            registry: Arc::clone(&self.servers),
            dcr: &parts.dcr,
            tools: &load,
            instructions: self.instructions.as_ref(),
            caches: &load,
            spec_fetcher: &parts.spec_fetcher,
            client: parts.client.as_ref(),
            id_jag_gap: parts.id_jag_gap.as_deref(),
        };
        let result = loader.load(&config, mcp_aliases.as_ref()).await;
        let held = self.servers.read().await;
        load.publish(&held, result.as_ref().err());
        // A failed load never primes, and a later install or a database row keeps this load from priming the ID.
        if result.is_ok() {
            prime_accepted(&load, &held);
        }
        drop(held);
        result?;
        self.snapshot_config_servers().await;
        // load_servers_from_config ends with initialize_tool_name_to_mcp_server_name_mapping
        if self.lister.lister.initialized() {
            self.mutator(&builder, &parts.rows).initialize_tool_owners();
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

    fn builder(&self) -> McpBuilder<'_> {
        let parts = &self.parts;
        ServerBuilder {
            decryptor: parts.cipher.as_ref(),
            env_cipher: parts.cipher.as_ref(),
            fetcher: &parts.fetcher,
            settings: &parts.discovery,
            stdio: &parts.stdio,
            slots: self.slots.as_ref(),
            prefixes: self.prefixes.clone(),
        }
    }

    fn mutator<'registry, Rows>(
        &'registry self,
        builder: &'registry McpBuilder<'registry>,
        rows: &'registry Rows,
    ) -> McpMutator<'registry, Rows>
    where
        Rows: ServerRows,
    {
        let parts = &self.parts;
        RegistryMutator {
            builder,
            registry: Arc::clone(&self.servers),
            slots: Arc::clone(&self.slots),
            rows,
            tools: &parts.sink,
            owners: Arc::clone(&self.owners),
            instructions: self.instructions.as_ref(),
            caches: &parts.invalidator,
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

impl ConfigLoad<'_> {
    fn publish(&self, held: &ServerRegistry, error: Option<&ConfigError>) {
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        let failed_spec = matches!(error, Some(ConfigError::OpenApi { .. }));
        if failed_spec {
            batch.staged.pop();
        }
        let sink = &self.live.parts.sink;
        let mut latest = sink.latest.lock().unwrap_or_else(PoisonError::into_inner);
        let mut specs = IndexMap::new();
        for (id, tools, origin) in batch.staged.drain(..) {
            // Invalidation follows a successful registry write. Only identical definitions need a tie-breaker.
            if origin.installed(held, &id).is_some()
                && let Some(current) = latest.get_mut(&id)
                && (Arc::ptr_eq(current, &origin) || current.as_ref() != origin.as_ref())
            {
                *current = origin;
                specs.insert(id, tools);
            }
        }
        drop(batch);
        // Even a failed spec leaves its server installed, which can change how a shared alias resolves.
        if failed_spec || !specs.is_empty() {
            let change = ToolChange::Configure(specs, server_names(held, &self.live.prefixes));
            sink.publish_tools(change, &self.live.owners);
        }
        drop(latest);
    }
}
