mod admin;
pub mod error;
pub mod parts;
pub mod ports;
mod tests;

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::task::Poll;
use std::time::Duration;
use std::vec::IntoIter;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::config_loader::config::McpServerConfig;
use betterlite_mcp::config_loader::error::ConfigError;
use betterlite_mcp::config_loader::loader::ConfigLoader;
use betterlite_mcp::credential_contracts::byok_cache::{
    BYOK_CREDENTIAL_CACHE_MAX_SIZE, BYOK_CREDENTIAL_CACHE_TTL_SECS, ByokCredentialCache,
    SystemClock,
};
use betterlite_mcp::discovery_slots::settings::DiscoverySettings;
use betterlite_mcp::oauth_metadata_cache::OAuthMetadataCache;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_reload::RegistryMutator;
use betterlite_mcp::registry_reload::cleanup::{
    ConfigOrigin, ToolRoutingCleanup as _, server_names,
};
use betterlite_mcp::registry_reload::owners::ToolOwnerInitialization as _;
use betterlite_mcp::registry_reload::ports::{
    LiveHydration, ServerNames, ServerRows, ServerTools, SharedToolOwners, ToolChange,
    ToolRegistrySink as _,
};
use betterlite_mcp::server_build::ServerBuilder;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_server_mcp::mcp::upstream_discovery::Lists;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use self::error::McpRegistryError;
use self::parts::{Collaborators, McpBuilder, McpMutator, collaborators, prefix_policy, readers};
use self::ports::{
    HttpMetadataFetcher, InstructionsCacheCell, McpSlots, ToolListerCell, prime_accepted,
};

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
        let batch = Mutex::new(ConfigBatch {
            origins: ConfigOrigin::from_config(&config, mcp_aliases.as_ref()).into_iter(),
            staged: Vec::new(),
            accepted: Vec::new(),
        });
        let load = ConfigLoad { live: self, batch };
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
        let result = load.drive(loader.load(&config, mcp_aliases.as_ref())).await;
        let held = self.servers.read().await;
        load.publish(Some(server_names(&held, &self.prefixes)), true);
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
    // The loader registers a fetched spec without awaiting, so a filled slot is a whole spec whenever the load suspends.
    async fn drive<F>(&self, load: F) -> Result<(), ConfigError>
    where
        F: Future<Output = Result<(), ConfigError>>,
    {
        let mut pending = pin!(load);
        poll_fn(|context| {
            let polled = pending.as_mut().poll(context);
            if polled.is_pending() {
                self.publish(None, false);
            }
            if matches!(polled, Poll::Ready(Err(ConfigError::OpenApi { .. }))) {
                // The failed spec's slot is the last one, and its ID keeps the handlers it served.
                self.batch
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .staged
                    .pop();
            }
            polled
        })
        .await
    }

    // An empty slot is a whole spec only once hydration starts, an install comes or the load ends.
    fn publish(&self, names: Option<ServerNames>, finished: bool) {
        let mut batch = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        let sink = &self.live.parts.sink;
        let latest = sink.latest.lock().unwrap_or_else(PoisonError::into_inner);
        let mut specs = IndexMap::new();
        let ready = batch
            .staged
            .extract_if(.., |(_, tools, _)| finished || !tools.is_empty());
        for (id, tools, origin) in ready {
            // A later write of the ID owns its routes, even when its definition looks identical.
            if latest
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &origin))
            {
                specs.insert(id, tools);
            }
        }
        drop(batch);
        let Some(installed) = names else {
            for (id, tools) in specs {
                let staged = IndexMap::from([(id, tools)]);
                sink.publish_tools(ToolChange::Stage(staged), &self.live.owners);
            }
            return;
        };
        sink.publish_tools(ToolChange::Configure(specs, installed), &self.live.owners);
    }
}
