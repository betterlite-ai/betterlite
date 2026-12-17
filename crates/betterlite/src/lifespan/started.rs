use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server::spend::{runtime::SpendRuntime, startup::SpendProducerHandle};
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_ops::database_startup::native::Running;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::background_jobs::ModelInfoRefresh;
use crate::deployment_sync::{DeploymentSync, ports::DatabaseHandle};
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::ports::TracingSession;
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;

// Values produced by startup and shared with serving and shutdown.
pub struct Started {
    pub database: bool,
    pub model_info: Option<ModelInfoRefresh>,
    pub tracing: Option<Box<dyn TracingSession>>,
    pub prometheus_directory: Option<PathBuf>,
    pub auth_cache: Arc<GatewayAuthCache>,
    pub failure_alerts: Arc<DbFailureAlerts>,
    pub database_handle: Option<DatabaseHandle>,
    pub running: Option<Running>,
    pub lifecycle: Option<DatabaseLifecycle>,
    pub proxy_state: Option<Arc<ProxyState>>,
    pub agents: Arc<AgentRegistry>,
    pub jwt_handler: JwtHandler,
    pub tasks: TaskTracker,
    pub health_cancel: CancellationToken,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub buffer_redis: Option<Arc<RedisCache>>,
    pub scheduler: Option<ProxyScheduler>,
    pub shutdown_state: Arc<ShutdownState>,
    pub gateway_requests: Arc<GatewayRequestAccumulator>,
    pub cache_writes: CacheWriteTracker,
    pub cache_runtime: Option<Arc<CacheRuntime>>,
    pub deployment_sync: Option<Arc<DeploymentSync>>,
    pub spend_producer: Option<Arc<SpendProducerHandle>>,
    pub spend_runtime: Option<Arc<SpendRuntime>>,
    pub billing_registry: Option<Arc<ActiveRecorderRegistry>>,
    pub environment: BTreeMap<String, String>,
}
