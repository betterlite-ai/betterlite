use std::sync::{Arc, Mutex, PoisonError, RwLock as StdRwLock};

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::mcp_env_values::StdioPolicy as ConfigStdioPolicy;
use betterlite_config::sso_identity_bridge::load_bridge_settings;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_mcp::config_loader::ports::OpenApiToolSink;
use betterlite_mcp::dcr_hydration::DcrHydration;
use betterlite_mcp::discovery_slots::DiscoverySlots;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::discovery_slots::settings::DiscoverySettings;
use betterlite_mcp::oauth_metadata_cache::OAuthMetadataCache;
use betterlite_mcp::openapi_tools::tool::OpenApiToolConfig;
use betterlite_mcp::openapi_tools::transport::ProxiedTransport;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::registry_reload::WarnedIds;
use betterlite_mcp::registry_reload::ports::{
    ServerTools, SharedToolOwners, ToolChange, ToolRegistrySink as _,
};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_prompts::arguments::json::Object;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
// ast-grep-ignore: no-long-names
use betterlite_server_management::sso_identity_bridge::provider::id_jag_assertion_capture_gap_at_startup as id_jag_gap;
use betterlite_server_mcp::mcp::upstream_discovery::Lists;
use tokio::sync::{OnceCell, RwLock as AsyncRwLock};
use tokio_util::task::TaskTracker;

use super::error::McpRegistryError;
use super::ports::{
    DatabaseSlot, DbClientStore, DbServerRows, DiscoveryInvalidator, HttpMetadataFetcher, McpSlots,
    RegistryToolSink,
};
use super::{ConfigLoad, McpRegistryInputs};
use crate::cache_settings_read::route::stored_cipher;

// RegistryMutator and ConfigLoader borrow these, so the registry owns them and lends them per call
pub struct Collaborators {
    pub database: DatabaseSlot,
    pub cipher: Arc<DbCipher>,
    pub fetcher: HttpMetadataFetcher,
    pub discovery: DiscoverySettings,
    pub stdio: ConfigStdioPolicy,
    pub rows: DbServerRows,
    pub sink: RegistryToolSink,
    pub invalidator: DiscoveryInvalidator,
    pub dcr: DcrHydration<DbClientStore>,
    pub tasks: TaskTracker,
    pub spec_fetcher: UserUrlFetcher<SystemResolver>,
    pub client: Arc<ProxiedClient>,
    pub warned_shadowed: WarnedIds,
    pub warned_capturing: WarnedIds,
    pub id_jag_gap: Option<String>,
}

// the values both the registry's readers and its collaborators hold
pub(super) struct Readers {
    pub(super) servers: SharedRegistry,
    pub(super) slots: Arc<McpSlots>,
    pub(super) lists: Arc<Lists>,
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) owners: SharedToolOwners,
    pub(super) oauth_metadata: OAuthMetadataCache,
}

pub(super) fn readers(
    config: &Config,
    fetcher: &HttpMetadataFetcher,
    discovery: &DiscoverySettings,
    tasks: &TaskTracker,
) -> Result<Readers, McpRegistryError> {
    let servers: SharedRegistry = Arc::new(AsyncRwLock::new(ServerRegistry::new(
        registry_settings(config),
        Vec::new(),
        Vec::new(),
    )));
    let slots = Arc::new(DiscoverySlots::new(
        Arc::clone(&servers),
        fetcher.clone(),
        TokioClock,
        discovery.clone(),
        tasks.clone(),
    ));
    let lists = Lists::new(&config.sections.mcp_discovery, Arc::new(TokioClock))?;
    Ok(Readers {
        servers,
        slots,
        lists: Arc::new(lists),
        tools: Arc::new(ToolRegistry::default()),
        owners: Arc::new(StdRwLock::new(ToolOwners::default())),
        oauth_metadata: OAuthMetadataCache::default(),
    })
}

pub(super) fn collaborators<L>(
    inputs: McpRegistryInputs<'_, L>,
    fetcher: HttpMetadataFetcher,
    discovery: DiscoverySettings,
    readers: &Readers,
) -> Collaborators
where
    L: EnvironmentLookup,
{
    let config = inputs.config;
    let cipher = stored_cipher(config.general_settings.cipher.clone());
    let database: DatabaseSlot = Arc::new(OnceCell::new_with(inputs.db));
    Collaborators {
        database: Arc::clone(&database),
        cipher: Arc::clone(&cipher),
        fetcher,
        discovery,
        stdio: config.sections.mcp_env_values.stdio.clone(),
        rows: DbServerRows {
            db: Arc::clone(&database),
            cipher,
        },
        sink: RegistryToolSink {
            registrations: Arc::default(),
            latest: Mutex::default(),
            tools: Arc::clone(&readers.tools),
            transport: Arc::new(ProxiedTransport(Arc::clone(&inputs.http))),
        },
        invalidator: DiscoveryInvalidator {
            lists: Arc::clone(&readers.lists),
            oauth_metadata: readers.oauth_metadata.clone(),
        },
        dcr: dcr_hydration(config, database),
        tasks: inputs.tasks,
        spec_fetcher: spec_fetcher(config),
        client: inputs.http,
        warned_shadowed: WarnedIds::default(),
        warned_capturing: WarnedIds::default(),
        id_jag_gap: id_jag_gap(&load_bridge_settings(inputs.environment)),
    }
}

// DcrHydration owns its cipher, so it gets its own copy of the stored cipher settings
fn dcr_hydration(config: &Config, db: DatabaseSlot) -> DcrHydration<DbClientStore> {
    DcrHydration {
        store: DbClientStore { db },
        cipher: DbCipher {
            settings: config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
    }
}

fn spec_fetcher(config: &Config) -> UserUrlFetcher<SystemResolver> {
    let policy = &config.sections.user_url_policy;
    UserUrlFetcher {
        validator: UrlValidator::new(
            SystemResolver,
            &policy.user_url_allowed_hosts,
            &Verification::Enabled,
        ),
        validation: policy.user_url_validation,
    }
}

fn registry_settings(config: &Config) -> RegistrySettings {
    let public = &config.sections.public_discovery;
    let internal_ip_ranges = match config
        .document
        .general_settings
        .get("mcp_internal_ip_ranges")
    {
        Some(ConfigValue::List(items)) => Some(
            items
                .iter()
                .filter_map(|item| match item {
                    ConfigValue::Text(text) => Some(text.clone()),
                    ConfigValue::Null
                    | ConfigValue::Bool(_)
                    | ConfigValue::Number(_)
                    | ConfigValue::List(_)
                    | ConfigValue::Object(_) => None,
                })
                .collect(),
        ),
        Some(_) | None => None,
    };
    RegistrySettings {
        public_mcp_servers: public.public_mcp_servers.clone().unwrap_or_default(),
        public_hub_strict: public.public_mcp_hub_strict,
        internal_ip_ranges,
    }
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
        entry.insert(name.to_owned(), Arc::clone(&tool));
        let latest = sink.latest.lock().unwrap_or_else(PoisonError::into_inner);
        // Each handler goes live as it registers, as LiteLLM's does, unless a later write of the ID took over.
        if latest
            .get(id.as_str())
            .is_some_and(|current| Arc::ptr_eq(current, origin))
        {
            let staged = ServerTools::from([(name.to_owned(), tool)]);
            sink.publish_tools(ToolChange::Stage(id.clone(), staged), &self.live.owners);
        }
        drop(latest);
    }

    // Publication resolves both spellings, and the registry initializes owners after the load.
    fn set_tool_owner(&self, _: &str, _: &str) {}
    fn rebuild_tool_name_mapping(&self) {}
}

pub(super) fn prefix_policy(config: &Config) -> PrefixPolicy {
    PrefixPolicy {
        separator: config.sections.mcp_env_values.prefix_separator.clone(),
        short_prefix_enabled: config.sections.mcp_gateway_env.short_tool_prefix,
    }
}
