#![allow(
    clippy::disallowed_types,
    reason = "the spend producer and audit service slots start empty and their owners fill each once"
)]

#[cfg(any(test, feature = "testing"))]
pub mod memory;
#[cfg(any(test, feature = "testing"))]
pub mod model_sync_offline;
#[cfg(any(test, feature = "testing"))]
pub mod offline;
mod tests;

use std::sync::{Arc, OnceLock, RwLock};

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::types::Config;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use betterlite_server_ops::policy_runtime::PolicyRuntime;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use tokio::sync::RwLock as AsyncRwLock;

use crate::admission_control::in_flight::InFlightRequests;
use crate::app::admin::roi::RoiSlot;
use crate::credentials::registry::CredentialRegistry;
use crate::health_readiness::shutdown_state::ShutdownState;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_router::handle::RouterHandle;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::listener::ListenerOptions;
use crate::shared_ports::cache::CacheRuntime;
use crate::spend::runtime::SpendRuntimeSlot;
use crate::spend::startup::SpendProducerHandle;
use crate::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use crate::state::shared::{
    SharedCli, SharedConfigSync, SharedGuardrails, SharedModelSync, SharedRedis, StrategiesSlot,
};

impl Clone for SharedRedis {
    fn clone(&self) -> Self {
        Self {
            factory: Arc::clone(&self.factory),
            usage: self.usage.clone(),
            buffer: self.buffer.clone(),
        }
    }
}

// the AuditService start built and stop drains; in-memory outputs leave it empty, since the service starts workers that need a runtime
pub type AuditServiceSlot = OnceLock<Arc<AuditService>>;

// the one instance of each value the lifespan's start made; Shared clones these and derives the rest once
pub struct StartupOutputs {
    pub db: Option<Arc<PostgresStore>>,
    pub db_reconnect: Option<Arc<ServingReconnect>>,
    // the startup database as prisma_client.db routes it; None when the proxy started without one
    pub routed_db: Option<RoutedStores>,
    pub redis: SharedRedis,
    pub model_sync: SharedModelSync,
    pub config_sync: SharedConfigSync,
    pub cli: SharedCli,
    pub auth_cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub cache: CacheRuntime,
    pub cache_writes: Arc<CacheWriteTracker>,
    // start's secret lookup and the environment map the overlay writes, which Shared copies once; Shared.secrets is its lookup
    pub live_secrets: LiveSecrets,
    // the custom_provider_map handlers and legacy settings the lifespan loaded once at its config step
    pub legacy_providers: Arc<LegacyProviders>,
    pub plugins: Arc<PluginRegistry>,
    pub jwt_signer: Arc<JwtSignerSlot>,
    pub proxy_logging: Arc<ProxyLogging>,
    pub callbacks: Arc<RwLock<CallbackRegistry>>,
    pub trace_receiver: Option<Arc<dyn TraceRuntime>>,
    pub guardrails: SharedGuardrails,
    pub policies: Arc<PolicyRuntime>,
    pub router: Arc<RouterHandle>,
    pub strategies: StrategiesSlot,
    pub credentials: Arc<CredentialRegistry>,
    pub periodic_reloads: Arc<PeriodicReloads>,
    pub model_reconcile_lock: ModelReconcileLock,
    pub gateway_requests: Arc<GatewayRequestAccumulator>,
    pub vantage_loggers: Arc<VantageLoggers>,
    pub spend_producer: Arc<OnceLock<SpendProducerHandle>>,
    // the ROI routes' state: mount_roi sets it once and the lifespan's refresh job reads it
    pub roi: Arc<RoiSlot>,
    pub spend_runtime: SpendRuntimeSlot,
    pub failure_alerts: Arc<DbFailureAlerts>,
    pub spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
    pub proxy_config: Arc<ProxyConfigState>,
    pub prompts: Arc<AsyncRwLock<InMemoryPromptRegistry>>,
    pub agents: Arc<AgentRegistry>,
    pub mcp_registry: Arc<McpRegistry>,
    pub vector_stores: Arc<VectorStores>,
    pub python_hooks: Arc<PythonHooks>,
    pub prometheus_registry: Arc<CollectorRegistry>,
    pub in_flight: Arc<InFlightRequests>,
    pub shutdown: Arc<ShutdownState>,
    pub tool_calls: Arc<ToolCallStore>,
    pub audit: Arc<AuditServiceSlot>,
    // ui_sso.py reads proxy_state's spend_logs_row_count on each request, so this reads the lifespan's live count
    pub spend_logs_row_count: Arc<dyn Fn() -> i64 + Send + Sync>,
}

pub struct ServerInputs {
    pub config: Config,
    pub chat: ChatExecutor,
    pub host: String,
    pub port: u16,
    pub startup: StartupOutputs,
    pub listener: ListenerOptions,
}
