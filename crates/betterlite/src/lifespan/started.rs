#![allow(
    clippy::disallowed_types,
    reason = "Started carries the store slot and the spend slots that stay empty until their owners fill them"
)]

pub mod model_sync;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_startup::router_list::RouterGuardrail;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::admission_control::in_flight::InFlightRequests;
use betterlite_server::app::admin::roi::RoiSlot;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::server::chat_setup::legacy_providers::LegacyProviders;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server::spend::{runtime::SpendRuntime, startup::SpendProducerHandle};
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server::state::shared::{SharedCli, SharedRedis, StrategiesSlot};
use betterlite_server_guardrails::guardrail_dispatch::classes::GuardrailClasses;
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::credentials::registry::CredentialRegistry;
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use betterlite_server_ops::policy_runtime::PolicyRuntime;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::background_jobs::ModelInfoRefresh;
use crate::background_jobs::ports::WorkerHeartbeat;
use crate::db_config_overlay::environ::Workers;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::{CleanupSchedulerSlot, DatabaseHandle};
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::ports::{Env, TraceStart};
use crate::lifespan::started::config_sync::ConfigSync;
use crate::lifespan::started::model_sync::ModelSync;
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;

pub mod config_sync;

// each Arc here is the one instance startup made; later code clones it
pub struct Started {
    pub tasks: TaskTracker,
    pub store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    // the read replica's store, filled right after the store slot; the guardrail rows read it
    pub reader_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    pub availability: Arc<Availability>,
    pub failure_alerts: Arc<DbFailureAlerts>,
    pub proxy_state: Arc<ProxyState>,
    // reads proxy_state on each call, the reader the UI settings route gets through StartupOutputs
    pub spend_logs_row_count: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub database: Option<DatabaseHandle>,
    pub redis: Arc<SharedRedis>,
    pub redis_factory: Arc<LiveClientFactory>,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub buffer_redis: Option<Arc<RedisCache>>,
    pub auth_cache: Arc<GatewayAuthCache>,
    pub cache: CacheRuntime,
    pub cache_writes: Arc<CacheWriteTracker>,
    pub spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
    pub cli_sso_cache: Arc<DualCache<LocalMemoryOps>>,
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<AsyncMutex<Env>>,
    pub router: Arc<RouterHandle>,
    pub strategies: StrategiesSlot,
    pub callbacks: Arc<RwLock<CallbackRegistry>>,
    pub trace_receiver: Option<Arc<dyn TraceRuntime>>,
    pub proxy_logging: Arc<ProxyLogging>,
    pub guardrail_runtime: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
    pub router_guardrails: Arc<Vec<RouterGuardrail>>,
    pub guardrail_classes: Arc<GuardrailClasses<DatabaseGuardrailRows>>,
    pub policy_registry: Arc<Mutex<PolicyRegistry>>,
    pub attachment_registry: Arc<Mutex<AttachmentRegistry>>,
    pub policies: Arc<PolicyRuntime>,
    pub tool_policies: Arc<Mutex<ToolPolicyRegistry>>,
    pub prompts: Arc<AsyncRwLock<InMemoryPromptRegistry>>,
    pub agents: Arc<AgentRegistry>,
    pub mcp_registry: Arc<McpRegistry>,
    pub vector_stores: Arc<VectorStores>,
    pub plugins: Arc<PluginRegistry>,
    pub credentials: Arc<CredentialRegistry>,
    pub jwt_signer: Arc<JwtSignerSlot>,
    pub python_hooks: Arc<PythonHooks>,
    // the custom_provider_map handlers load_config imported, which the server serves custom providers from
    pub legacy_providers: Arc<LegacyProviders>,
    pub gateway_requests: Arc<GatewayRequestAccumulator>,
    pub proxy_config: Arc<ProxyConfigState>,
    pub config_sync: ConfigSync,
    pub periodic_reloads: Arc<PeriodicReloads>,
    pub model_sync: ModelSync,
    pub cli: SharedCli,
    pub model_reconcile_lock: ModelReconcileLock,
    pub vantage_loggers: Arc<VantageLoggers>,
    pub prometheus_registry: Arc<CollectorRegistry>,
    pub shutdown: Arc<ShutdownState>,
    pub in_flight: Arc<InFlightRequests>,
    pub spend_producer: Arc<OnceLock<SpendProducerHandle>>,
    pub spend_runtime: Arc<OnceLock<Arc<SpendRuntime>>>,
    // the ROI slot the refresh job reads and mount_roi fills
    pub roi: Arc<RoiSlot>,
    // the slot the deployment sync reads the scheduler from, set once with the Arc stop keeps
    pub cleanup_scheduler: Arc<CleanupSchedulerSlot>,
    pub tool_calls: Arc<ToolCallStore>,
    pub stop: StopParts,
}

// what only stop reads
pub struct StopParts {
    pub(crate) audit: Arc<AuditService>,
    pub(crate) running: Option<Running>,
    pub(crate) lifecycle: Option<DatabaseLifecycle>,
    // the one proxy scheduler, shared with the deployment sync through its cleanup slot
    pub(crate) scheduler: Option<Arc<AsyncMutex<ProxyScheduler>>>,
    pub(crate) heartbeat: Option<Arc<dyn WorkerHeartbeat>>,
    pub(crate) model_info: Option<ModelInfoRefresh>,
    pub(crate) tracing: Option<TraceStart>,
    pub(crate) jwt_handler: JwtHandler,
    pub(crate) health_cancel: CancellationToken,
    pub(crate) deployment_sync: Option<Arc<DeploymentSync>>,
    pub(crate) config_workers: Arc<Workers>,
    pub(crate) billing_registry: Option<Arc<ActiveRecorderRegistry>>,
    pub(crate) prometheus_directory: Option<PathBuf>,
    pub(crate) environment: Env,
}
