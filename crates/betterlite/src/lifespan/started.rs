use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_server::admission_control::in_flight::InFlightRequests;
use betterlite_server::credentials::registry::CredentialRegistry;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server::spend::{runtime::SpendRuntime, startup::SpendProducerHandle};
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use tokio::sync::RwLock as AsyncRwLock;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::background_jobs::ModelInfoRefresh;
use crate::deployment_sync::{DeploymentSync, ports::DatabaseHandle};
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::ports::Env;
use crate::lifespan::ports::TracingSession;
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use tokio::sync::Mutex as AsyncMutex;

// Values produced by startup and shared with serving and shutdown.
pub struct Started {
    pub database: Option<DatabaseHandle>,
    pub model_info: Option<ModelInfoRefresh>,
    pub tracing: Option<Box<dyn TracingSession>>,
    pub prometheus_directory: Option<PathBuf>,
    pub auth_cache: Arc<GatewayAuthCache>,
    pub proxy_logging: Arc<ProxyLogging>,
    pub callbacks: Arc<AsyncRwLock<CallbackRegistry>>,
    pub plugins: Arc<PluginRegistry>,
    pub credentials: Arc<CredentialRegistry>,
    pub jwt_signer: Arc<JwtSignerSlot>,
    pub prompts: Arc<AsyncRwLock<InMemoryPromptRegistry>>,
    pub python_hooks: Arc<PythonHooks>,
    pub failure_alerts: Arc<DbFailureAlerts>,
    pub store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    pub availability: Arc<Availability>,
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<AsyncMutex<Env>>,
    pub spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
    pub cli_sso_cache: Arc<DualCache<LocalMemoryOps>>,
    pub redis_factory: Arc<LiveClientFactory>,
    pub(crate) sync_values: crate::lifespan::sync_wiring::values::SyncValues,
    pub(crate) running: Option<Running>,
    pub(crate) lifecycle: Option<DatabaseLifecycle>,
    pub proxy_state: Arc<ProxyState>,
    pub agents: Arc<AgentRegistry>,
    pub jwt_handler: JwtHandler,
    pub tasks: TaskTracker,
    pub health_cancel: CancellationToken,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub buffer_redis: Option<Arc<RedisCache>>,
    pub scheduler: Option<ProxyScheduler>,
    pub shutdown: Arc<ShutdownState>,
    pub prometheus_registry: Arc<betterlite_prometheus::collector_registry::CollectorRegistry>,
    pub in_flight: Arc<InFlightRequests>,
    pub gateway_requests: Arc<GatewayRequestAccumulator>,
    pub cache_writes: Arc<CacheWriteTracker>,
    pub cache: CacheRuntime,
    pub router: Arc<RouterHandle>,
    pub deployment_sync: Option<Arc<DeploymentSync>>,
    pub spend_producer: Arc<OnceLock<SpendProducerHandle>>,
    pub spend_runtime: Arc<OnceLock<Arc<SpendRuntime>>>,
    pub billing_registry: Option<Arc<ActiveRecorderRegistry>>,
    pub(crate) shutdown_environment: BTreeMap<String, String>,
}
