mod admin;
pub mod error;
pub mod parts;
pub mod ports;
mod tests;

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::ptr;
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
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_reload::RegistryMutator;
use betterlite_mcp::registry_reload::cleanup::{ConfigOrigin, ToolRoutingCleanup as _};
use betterlite_mcp::registry_reload::owners::ToolOwnerInitialization as _;
use betterlite_mcp::registry_reload::ports::{
    LiveHydration, ServerRows, ServerTools, SharedToolOwners, ToolChange, ToolRegistrySink as _,
};
use betterlite_mcp::server_build::ServerBuilder;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_server_mcp::mcp::upstream_discovery::Lists;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use self::error::McpRegistryError;
use self::parts::{Collaborators, collaborators, prefix_policy, prepare_load, readers};
use self::ports::{
    DbClientStore, DiscoveryInvalidator, HttpMetadataFetcher, InstructionsCacheCell, McpSlots,
    RegistryToolSink, ToolListerCell,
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
    batch: Arc<Mutex<ConfigBatch>>,
}

struct ConfigBatch {
    origins: IntoIter<Arc<ConfigOrigin>>,
    staged: Option<(String, ServerTools, Arc<ConfigOrigin>)>,
    accepted: Vec<(String, Arc<ConfigOrigin>)>,
    sink: RegistryToolSink,
    owners: SharedToolOwners,
}

impl McpRegistry {
    pub fn new<L>(inputs: McpRegistryInputs<'_, L>) -> Result<Self, McpRegistryError>
    where
        L: EnvironmentLookup,
    {
        let discovery = DiscoverySettings::from_lookup(inputs.environment)?;
        let fetcher = HttpMetadataFetcher {
            client: Arc::clone(&inputs.http),
            before_discovery: None,
        };
        let held = readers(inputs.config, &fetcher, &discovery, &inputs.tasks)?;
        let prefixes = prefix_policy(inputs.config);
        let parts = collaborators(inputs, fetcher, discovery, &held);
        Ok(Self {
            servers: held.servers,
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
        let parts = &self.parts;
        let (load, fetcher) = prepare_load(self, &config, mcp_aliases.as_ref());
        let mut builder = self.builder();
        builder.fetcher = &fetcher;
        let dcr = LiveHydration {
            inner: &parts.dcr,
            generations: &parts.sink,
            registry: Arc::clone(&self.servers),
        };
        let loader = ConfigLoader {
            builder: &builder,
            slots: &self.slots,
            registry: Arc::clone(&self.servers),
            dcr: &dcr,
            tools: &load,
            instructions: self.instructions.as_ref(),
            caches: &load,
            spec_fetcher: &parts.spec_fetcher,
            client: parts.client.as_ref(),
            id_jag_gap: parts.id_jag_gap.as_deref(),
        };
        let mut loading = Box::pin(loader.load(&config, mcp_aliases.as_ref()));
        // Registration never awaits once a spec arrives, so a filled slot at any suspension is a whole spec.
        let result = poll_fn(|context| {
            let polled = loading.as_mut().poll(context);
            if polled.is_pending() {
                ConfigBatch::publish(&load.batch, false);
            }
            polled
        })
        .await;
        // A later entry can fail validation before installing. Only a spec error discards the pending slot.
        if !matches!(result, Err(ConfigError::OpenApi { .. })) {
            ConfigBatch::publish(&load.batch, true);
        }
        result?;
        self.finish_config_load(&load).await;
        // load_servers_from_config ends with initialize_tool_name_to_mcp_server_name_mapping
        if self.lister.lister.initialized() {
            self.mutator(&builder, &parts.rows).initialize_tool_owners();
        }
        Ok(())
    }

    async fn finish_config_load(&self, load: &ConfigLoad<'_>) {
        let held = self.servers.read().await;
        let served = held.get_registry();
        let batch = load.batch.lock().unwrap_or_else(PoisonError::into_inner);
        for (id, origin) in &batch.accepted {
            let current = self.parts.sink.config_generation(id);
            if current.is_some_and(|now| Arc::ptr_eq(&now, origin))
                && let Some(server) = origin.installed(&held, id)
                && served.iter().any(|live| ptr::addr_eq(*live, server))
            {
                drop(self.slots.prime_one(server));
            }
        }
        drop(batch);
        let configured = served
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

impl ConfigBatch {
    fn publish(batch: &Mutex<Self>, settled: bool) {
        let mut ready = batch.lock().unwrap_or_else(PoisonError::into_inner);
        let staged = ready.staged.take_if(|spec| settled || !spec.1.is_empty());
        let Some((id, tools, origin)) = staged else {
            return;
        };
        let sink = &ready.sink;
        let latest = sink.latest.lock().unwrap_or_else(PoisonError::into_inner);
        // Keep the generation guard through publication, even for an empty replacement.
        if latest.get(&id).is_some_and(|now| Arc::ptr_eq(now, &origin)) {
            let specs = IndexMap::from([(id, tools)]);
            sink.publish_tools(ToolChange::Stage(specs), &ready.owners);
        }
    }
}
