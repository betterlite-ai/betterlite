#![allow(
    clippy::disallowed_types,
    reason = "the spend producer, pass-through logging, MCP area, router completion, strategy registration and SSO slots start empty and their owners fill each once"
)]

pub mod general_settings;
#[cfg(any(test, feature = "testing"))]
pub mod offline;
mod tests;

use super::ServerState;
use axum::Router;
use betterlite_logging::logging_success::ports::StreamAssembler;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::redis_failure_policy::Settings as FailureSettings;
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use betterlite_server_ops::redis_cache_wiring::build::{
    RedisCacheRequest, RedisCacheWiring, RedisCacheWiringError,
};
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::{PodLockManager, cache::RedisLockCache};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_startup::router_list::RouterGuardrail;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_service_events::pipeline::ServicePipeline;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::{reload::CatalogService, source::CatalogStore};
use betterlite_policy::{attachment::AttachmentRegistry, registry::PolicyRegistry};
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_server_base::route_read_through::ModelReadThrough;
use betterlite_server_guardrails::guardrail_dispatch::classes::GuardrailClasses;
use betterlite_server_inference::router_preview_validation::catalog::AutoRouterCatalog;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::model_team_assignment::types::ModelEviction;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::sso::settings::Generation;
use betterlite_server_management::sso_settings_routes::state::SharedRuntimeEnvironment;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_mcp::search_tool_refresh::RouterSearchRefresh;
use betterlite_server_mcp::search_tool_routes::state::ConfigSearchTools;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPort;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use betterlite_server_ops::policy_runtime::PolicyRuntime;
use betterlite_server_ops::reload_routes::ports::{CatalogReload, ReloadConfigStore};
use betterlite_server_ops::server_registries::PassThroughState;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use betterlite_server_ops::settings_services::ports::LitellmSettingPublisher;
use betterlite_server_spend::cost_settings_routes::port::ConfigOverlayPort as CostPort;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, watch};

use crate::admission_control::in_flight::InFlightRequests;
use crate::app::admin::roi::{RoiSlot, gateway::GatewayApp};
use crate::app::inference::router_completion::AssembledCompletion;
use crate::app::mcp::state::McpState;
use crate::app::spend::cli_writer_store;
use crate::budget_services::BudgetServices;
use crate::cache_settings_update::manager::CacheSettingsManager;
use crate::credentials::registry::CredentialRegistry;
use crate::health_readiness::shutdown_state::ShutdownState;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::pre_call::rewrites::CliOverrides;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;
use crate::routing::strategy_registration::LiveStrategies;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::shared_ports::agents::SharedAgents;
use crate::shared_ports::cache::{ResponseCacheReinit, ResponseCacheSlot};
use crate::shared_ports::settings::ProxySettingsStore;
use crate::spend::{runtime::SpendRuntimeSlot, startup::SpendProducerHandle};
use crate::state::{audit_sink, auth_key_lookup::failure_hook::DbFailureAlerts};

// the lifespan's Redis clients; a part that needs its own client builds it with this factory
pub struct SharedRedis {
    pub factory: Arc<LiveClientFactory>,
    pub usage: Option<Arc<RedisCache>>,
    pub buffer: Option<Arc<RedisCache>>,
}

// the lifespan's model sync values: the one deployment sync, read-through, cost map and beta loader every route reads
#[derive(Clone)]
pub struct SharedModelSync {
    pub deployment_sync: Arc<dyn DeploymentSyncPort>,
    pub auto_router_catalog: Arc<dyn AutoRouterCatalog>,
    pub eviction: Arc<dyn ModelEviction>,
    pub model_read_through: Option<Arc<dyn ModelReadThrough>>,
    pub cost_map: Arc<CatalogService>,
    pub beta_headers: Arc<BetaConfigLoader>,
    // the timer's own cost map source, so a manual reload is the one every cost read sees
    pub catalog_reload: Arc<dyn CatalogReload>,
    // the LiteLLM_Config rows the reload routes write; None without a database
    pub reload_config: Option<Arc<dyn ReloadConfigStore>>,
    pub spend_lock: Arc<PodLockManager<RedisLockCache>>,
    // the server's logging wiring sets its service pipeline here, which the lock manager's events wait on
    pub lock_events: Arc<OnceLock<Arc<ServicePipeline>>>,
    // the search tool routes read the config through the overlay reload and refresh through the one object sync
    pub search_tools: Arc<dyn ConfigSearchTools>,
    pub search_refresh: Arc<dyn RouterSearchRefresh>,
}

// the config sync values this crate can name; the overlay state and the object sync are binary crate types, so they stay in Started
#[derive(Clone)]
pub struct SharedConfigSync {
    pub pass_through: Arc<PassThroughState>,
    pub config_overlay: Arc<dyn ConfigOverlayPort>,
    pub runtime_overrides: Arc<RuntimeOverrides>,
    // the overlay's live ProxyConfigState behind its one lock, so a settings write and the next reload see the same config
    pub live_config: Arc<AsyncMutex<ProxyConfigState>>,
    // litellm_config_cache and the cipher every LiteLLM_Config write seals its values with
    pub cipher: Arc<DbCipher>,
    pub config_cache: Arc<DualCache<LocalMemoryOps>>,
    pub config_ttl_seconds: f64,
}

// B063's SSO settings generation and its keyed and public routers, built once before the routes mount; the settings routes publish a new generation and edit the environment
pub struct SharedSso {
    pub settings: watch::Sender<Arc<Generation>>,
    pub environment: Arc<SharedRuntimeEnvironment>,
    pub keyed: Router,
    pub public: Router,
}

// the --model quick start's values, which LiteLLM keeps in proxy_server's user_model and user_* globals
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SharedCli {
    pub user_model: Option<String>,
    pub cli_overrides: CliOverrides,
}

pub struct SharedGuardrails {
    pub runtime: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
    pub router_list: Arc<Vec<RouterGuardrail>>,
    pub classes: Arc<GuardrailClasses<DatabaseGuardrailRows>>,
}

pub struct Shared {
    // the executor's live cost map, which model_sync.cost_map swaps; a per-call reader loads it once per request
    pub model_cost: Arc<CatalogStore>,
    pub client: ProxiedClient,
    pub http: ProxiedClient,
    pub aws_credentials: AwsCredentialChain,
    pub environment: BTreeMap<String, String>,
    pub python_hooks: Arc<PythonHooks>,
    // the custom_provider_map handlers and the legacy settings start loaded once
    pub legacy_providers: Arc<LegacyProviders>,
    pub stream_assembler: Arc<dyn StreamAssembler>,
    pub prometheus_registry: Arc<CollectorRegistry>,
    pub in_flight: Arc<InFlightRequests>,
    pub shutdown: Arc<ShutdownState>,
    pub db: Option<Arc<PostgresStore>>,
    // the reconnect the startup database opened with, so every server retry shares its cooldown; None exactly when db is
    pub db_reconnect: Option<Arc<ServingReconnect>>,
    // the startup database's writer, reader and shared flags; routed_stores reads it
    pub routed_db: Option<RoutedStores>,
    pub redis: SharedRedis,
    pub model_sync: SharedModelSync,
    pub config_sync: SharedConfigSync,
    pub cli: SharedCli,
    pub auth_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub cache: Arc<DualCache<LocalMemoryOps>>,
    pub tool_calls: Arc<ToolCallStore>,
    pub response_cache: Arc<ResponseCacheSlot>,
    pub cache_reinit: Arc<ResponseCacheReinit>,
    pub cache_settings: Arc<CacheSettingsManager>,
    pub cache_writes: Arc<CacheWriteTracker>,
    pub secrets: Arc<SecretLookup>,
    pub live_secrets: LiveSecrets,
    pub plugins: Arc<PluginRegistry>,
    pub jwt_signer: Arc<JwtSignerSlot>,
    pub proxy_logging: Arc<ProxyLogging>,
    pub callbacks: Arc<RwLock<CallbackRegistry>>,
    // the one holder of the semantic tool filter hook, listed by proxy_logging as litellm.callbacks lists it
    pub semantic_filter: Arc<SemanticFilterSlot>,
    pub guardrails: SharedGuardrails,
    pub policy_registry: Arc<Mutex<PolicyRegistry>>,
    pub attachment_registry: Arc<Mutex<AttachmentRegistry>>,
    pub policies: Arc<PolicyRuntime>,
    pub router: Arc<RouterHandle>,
    pub router_views: Arc<RouterViews>,
    pub credentials: Arc<CredentialRegistry>,
    pub periodic_reloads: Arc<PeriodicReloads>,
    pub model_reconcile_lock: ModelReconcileLock,
    pub gateway_requests: Arc<GatewayRequestAccumulator>,
    pub vantage_loggers: Arc<VantageLoggers>,
    pub spend_producer: Arc<OnceLock<SpendProducerHandle>>,
    // the one ROI state: mount_roi sets it for the routes and the lifespan's refresh job
    pub roi: Arc<RoiSlot>,
    // the served application the ROI estimator calls in process, installed by server launch
    pub roi_gateway: Arc<GatewayApp>,
    // the lifespan start's one spend runtime slot, which stop drains
    pub spend_runtime: SpendRuntimeSlot,
    pub failure_alerts: Arc<DbFailureAlerts>,
    pub spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
    pub proxy_config: Arc<ProxyConfigState>,
    pub prompts: Arc<AsyncRwLock<InMemoryPromptRegistry>>,
    pub agents: Arc<SharedAgents>,
    pub mcp_registry: Arc<McpRegistry>,
    // the one vector store and index registry config boot and the database loaders fill
    pub vector_stores: Arc<VectorStores>,
    pub budget: Arc<BudgetServices>,
    // the one proxy_config the config, pass-through and settings routes read and save general_settings through
    pub general_settings: Arc<ProxySettingsStore>,
    pub cost_settings: Arc<dyn CostPort>,
    pub setting_publisher: Arc<dyn LitellmSettingPublisher>,
    // the one audit pipeline: the sink, its spawner and the key-event audit every management route shares
    pub audit: Arc<audit_sink::Parts>,
    // the trace receiver the routes read, None while no trace store runs
    pub trace_receiver: Option<Arc<dyn TraceRuntime>>,
    pub pass_through_logging: OnceLock<Arc<PassThroughRuntime>>,
    pub mcp_area: OnceLock<Arc<McpState>>,
    pub router_completion: OnceLock<AssembledCompletion>,
    // the router's strategy registries, which server start fills and the deployment sync shares
    pub strategies: StrategiesSlot,
    // the lifespan's live spend log row count, read on each /sso/get/ui_settings request
    pub spend_logs_row_count: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub sso: OnceLock<SharedSso>,
}

// the strategy registration slot, empty until server start registers the loaded config
pub type StrategiesSlot = Arc<OnceLock<Arc<LiveStrategies>>>;

pub(crate) struct CacheEvents(pub(crate) &'static str);

impl ServiceHooks for CacheEvents {
    fn success(&self, _event: &ServiceEvent) {}
    fn failure(&self, event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {
        tracing::warn!(operation = event.call_type, "{}", self.0);
    }
}

pub(crate) async fn connect_redis<E>(
    state: &ServerState,
    events: CacheEvents,
    request: RedisCacheRequest,
    environment: &E,
) -> Result<Arc<RedisCache>, RedisCacheWiringError>
where
    E: EnvironmentLookup + Sync,
{
    let started = Instant::now();
    let wiring = RedisCacheWiring {
        factory: Arc::clone(&state.shared.redis.factory),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(events),
        policy: FailureSettings::from(&state.config.sections.redis_failure_policy),
        clock: Arc::new(move || started.elapsed()),
        default_ttl: 60,
        default_major_version: 7,
    };
    wiring.build(request, environment).await.map(Arc::new)
}

// prisma_client.db for every server read: the startup database, or the CLI writer alone when the proxy started without one
pub(crate) fn routed_stores(state: &Arc<ServerState>) -> Option<RoutedStores> {
    state
        .shared
        .routed_db
        .clone()
        .or_else(|| cli_writer_store(state).map(RoutedStores::writer_only))
}

// the same stores for wiring that holds only Shared: a database handed over without routing serves as the writer alone
#[must_use]
pub(crate) fn shared_stores(shared: &Shared) -> Option<RoutedStores> {
    shared
        .routed_db
        .clone()
        .or_else(|| shared.db.clone().map(RoutedStores::writer_only))
}
