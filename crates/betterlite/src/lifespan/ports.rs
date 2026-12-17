use std::{collections::BTreeMap, sync::Arc};

use crate::proxy_state::ProxyState;
use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::HealthFailureReporter;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::server::error::ChatSetupError;
use betterlite_server::server::{self, ServerError};
use betterlite_server::shared_ports::cache::{CacheAttachTargets, CacheRuntime};
use betterlite_server::spend::{runtime::SpendRuntime, startup::SpendProducerHandle};
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::database_startup::native::Running;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use thiserror::Error;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::{auth_cache::GatewayAuthCache, error::StepError, initialize::CliModelConfig};
use crate::background_jobs::{BackgroundJobInputs, ModelInfoRefresh, RegisteredJobs};
use crate::deployment_sync::{DeploymentSync, ports::DatabaseHandle};
use crate::job_scheduler::{BoxFuture, JobFn, ProxyScheduler};
use crate::startup_checks::database_steps::{OpenDatabase, lifecycle::DatabaseLifecycle};
use crate::verbose_levels::LevelPlan;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownStep {
    RemoveModelInfoJob,
    PauseScheduledJobs,
    StartShutdown,
    WaitForDrain,
    StopTokenRefresh,
    StopHealthWatchdog,
    StopViewSetup,
    DrainSpendProducer,
    StopInFlightJobs,
    FlushSpendCounters,
    DrainSpendLogs,
    StopConfigSync,
    StopAuthInvalidation,
    DeregisterHeartbeat,
    FlushGatewayRequests,
    DisconnectDatabase,
    DrainPostCallRedisBatches,
    DisconnectResponseCache,
    CloseJwtHandler,
    CloseWriterClient,
    BillingMetricsShutdown,
}

impl ShutdownStep {
    #[must_use]
    pub const fn tolerated_message(self) -> Option<&'static str> {
        match self {
            Self::StopTokenRefresh => Some("Error stopping token refresh task"),
            Self::StopHealthWatchdog => Some("Error stopping DB health watchdog task"),
            Self::StopViewSetup => Some("Error stopping the spend view setup task"),
            Self::StopInFlightJobs => Some("Error stopping in-flight scheduled jobs"),
            Self::FlushSpendCounters => Some("Error flushing spend counters on shutdown"),
            Self::DrainSpendLogs => Some("Error flushing spend logs queue on shutdown"),
            Self::RemoveModelInfoJob
            | Self::PauseScheduledJobs
            | Self::StartShutdown
            | Self::WaitForDrain
            | Self::DrainSpendProducer
            | Self::StopConfigSync
            | Self::StopAuthInvalidation
            | Self::DeregisterHeartbeat
            | Self::FlushGatewayRequests
            | Self::DisconnectDatabase
            | Self::DrainPostCallRedisBatches
            | Self::DisconnectResponseCache
            | Self::CloseJwtHandler
            | Self::CloseWriterClient
            | Self::BillingMetricsShutdown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentGrantMigration {
    pub rewritten: usize,
    pub missed: usize,
}

#[derive(Debug, Error)]
pub enum ServeError {
    #[error("the deployment picker could not be seeded from the OS")]
    Random,
    #[error(transparent)]
    ChatSetup(#[from] ChatSetupError),
    #[error(transparent)]
    Server(#[from] ServerError),
}

pub type Env = BTreeMap<String, String>;
pub type Db<'run> = &'run DatabaseHandle;
pub type Job<'run> = &'run mut ModelInfoRefresh;
pub type SchedRef<'run> = Option<&'run mut ProxyScheduler>;
pub type RuntimeRef<'run> = Option<&'run Arc<SpendRuntime>>;
pub type SyncRef<'run> = Option<&'run Arc<DeploymentSync>>;
pub type ProducerRef<'run> = Option<&'run SpendProducerHandle>;
pub type GatewayRef<'run> = &'run GatewayRequestAccumulator;
pub type RegistryRef<'run> = Option<&'run Arc<ActiveRecorderRegistry>>;
pub type StepResult<T> = Result<T, StepError>;
pub type StepFuture<'run, T> = BoxFuture<'run, StepResult<T>>;
pub type StepUnit<'run> = StepFuture<'run, ()>;

#[derive(Clone, Copy)]
pub struct UsageRedisInputs<'run> {
    pub db: Option<Db<'run>>,
    pub config: &'run Config,
    pub env: &'run Env,
    pub lookup: &'run SecretLookup,
    pub previous: Option<&'run Arc<RedisCache>>,
    pub targets: Option<&'run CacheAttachTargets>,
    pub factory: &'run Arc<LiveClientFactory>,
}

pub struct ModelInfoRefreshRequest<'run> {
    pub config: &'run Config,
    pub env: &'run Env,
    pub refresh: Option<JobFn>,
    pub scheduler: Option<&'run mut ProxyScheduler>,
    pub general_settings: SettingsStore,
}

#[derive(Clone, Copy)]
pub struct ServeAddress<'serve> {
    pub host: &'serve str,
    pub port: u16,
}

pub trait ProxyServe: Send + Sync {
    fn run<'serve>(
        &'serve self,
        config: Config,
        chat: ChatExecutor,
        environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
        python_hooks: Arc<PythonHooks>,
    ) -> BoxFuture<'serve, Result<(), ServeError>>;
}

pub struct RealProxyServe;

impl ProxyServe for RealProxyServe {
    #[cfg_attr(test, mutants::skip)]
    fn run<'serve>(
        &'serve self,
        config: Config,
        environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
        python_hooks: Arc<PythonHooks>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        Box::pin(async move {
            server::run(config, chat, address.host, address.port, python_hooks).await?;
            Ok(())
        })
    }
}

pub trait TracingSession: Send + Sync {
    fn close(&self) -> BoxFuture<'_, Result<(), StepError>>;
}

pub trait StartupSteps: Send + Sync {
    fn apply_verbose_levels(&self, plan: LevelPlan);
    fn configure_timezones<'run>(&'run self, _config: &'run Config) -> StepUnit<'run> {
        Box::pin(async { Ok(()) })
    }
    fn timezones(&self) -> TimeZoneDatabase {
        TimeZoneDatabase::bundled()
    }
    fn configure_runtime(&self, _tasks: TaskTracker, _health_cancel: CancellationToken) {}
    fn cache_inputs(&self) -> (Option<Arc<CacheAttachTargets>>, Option<Arc<RedisCache>>) {
        (None, None)
    }
    fn install_cache_inputs(
        &self,
        _targets: Arc<CacheAttachTargets>,
        _usage_redis: Option<Arc<RedisCache>>,
    ) {
    }
    fn startup_event<'run>(
        &'run self,
        logging: &'run ProxyLogging,
        router: Arc<RouterHandle>,
        usage_redis: Option<Arc<RedisCache>>,
    ) -> StepUnit<'run> {
        Box::pin(async move {
            betterlite_server::proxy_logging::startup::startup_event(
                logging,
                Some(Arc::new(betterlite_server::router_views::RouterViews {
                    handle: router,
                })),
                usage_redis,
            )
            .map_err(|error| StepError::new("startup_event", error))
        })
    }
    fn coordination_settings(&self, config: &Config) -> StepResult<CoordinationGeneralSettings>;
    fn max_budget(&self, config: &Config) -> Decimal;
    fn database_setup<'run>(
        &'run self,
        config: &'run Config,
        env: &'run Env,
        lookup: &'run SecretLookup,
        reporter: Arc<dyn HealthFailureReporter>,
        state: Arc<ProxyState>,
        availability: Arc<Availability>,
    ) -> StepFuture<'run, Option<OpenDatabase>>;
    fn migrations<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run>;
    fn password_migration<'run>(&'run self, db: Db<'run>) -> StepFuture<'run, String>;
    fn agent_grant_migration<'run>(
        &'run self,
        db: Db<'run>,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, AgentGrantMigration>;
    fn select_usage_redis<'run>(
        &'run self,
        inputs: UsageRedisInputs<'run>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>>;
    fn build_buffer_redis<'run>(
        &'run self,
        usage_redis: Option<&'run Arc<RedisCache>>,
        cfg: &'run Config,
        env: &'run Env,
        factory: &'run Arc<LiveClientFactory>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>>;
    fn jwt_auth<'run>(
        &'run self,
        cache: &'run Arc<GatewayAuthCache>,
        cfg: &'run Config,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, JwtHandler>;
    fn install_cli_model<'model>(
        &'model self,
        model: &'model CliModelConfig,
    ) -> StepFuture<'model, ()>;
    fn prompt_injection<'run>(&'run self, cfg: &'run Config) -> StepUnit<'run>;
    fn proxy_budget<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run>;
    fn warm_spend<'run>(
        &'run self,
        db: Db<'run>,
        cfg: &'run Config,
        cache: &'run Arc<GatewayAuthCache>,
    ) -> StepUnit<'run>;
    fn register_jobs(&self, inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs>;
    fn background_jobs(&self) -> StepFuture<'_, Option<RegisteredJobs>> {
        Box::pin(async { Ok(None::<RegisteredJobs>) })
    }
    fn default_team_budgets<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run>;
    fn ui_settings<'run>(
        &'run self,
        db: Db<'run>,
        cfg: &'run Config,
    ) -> StepFuture<'run, SettingsStore>;
    fn general_settings_store(&self, _config: &Config) -> SettingsStore {
        SettingsStore::from(Section::GeneralSettings)
    }
    fn background_health_checks<'run>(
        &'run self,
        db: Option<Db<'run>>,
        cfg: &'run Config,
    ) -> StepUnit<'run>;
    fn adaptive_router_flusher(&self) -> StepUnit<'_>;
    fn router_refresh<'run>(
        &'run self,
        _cfg: &'run Config,
        _env: &'run Env,
    ) -> StepFuture<'run, Option<JobFn>> {
        Box::pin(async { Ok(None::<JobFn>) })
    }
    fn model_info_refresh<'run>(
        &'run self,
        request: ModelInfoRefreshRequest<'run>,
    ) -> StepFuture<'run, ModelInfoRefresh>;
    fn roi_scheduled_sync<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run>;
    fn start_tracing(&self) -> StepFuture<'_, Option<Box<dyn TracingSession>>>;
}

pub trait ShutdownSteps: Send + Sync {
    fn remove_info_job<'run>(&'run self, job: Job<'run>, sched: SchedRef<'run>) -> StepUnit<'run>;
    fn pause_scheduled_jobs<'run>(&'run self, scheduler: SchedRef<'run>) -> StepUnit<'run>;
    fn start_shutdown<'run>(&'run self, state: &'run ShutdownState) -> StepUnit<'run>;
    fn wait_for_drain<'run>(&'run self, state: &'run ShutdownState) -> StepUnit<'run>;
    fn stop_token_refresh<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run>;
    fn stop_health_watchdog<'run>(&'run self, lifecycle: &'run DatabaseLifecycle)
    -> StepUnit<'run>;
    fn stop_view_setup(&self) -> StepUnit<'_>;
    fn drain_spend_producer<'run>(&'run self, producer: ProducerRef<'run>) -> StepUnit<'run>;
    fn stop_in_flight_jobs<'run>(
        &'run self,
        scheduler: SchedRef<'run>,
        env: &'run Env,
    ) -> StepUnit<'run>;
    fn flush_spend_counters<'run>(&'run self, runtime: RuntimeRef<'run>) -> StepUnit<'run>;
    fn drain_spend_logs<'run>(&'run self, runtime: RuntimeRef<'run>) -> StepUnit<'run>;
    fn stop_config_sync<'run>(&'run self, sync: SyncRef<'run>) -> StepUnit<'run>;
    fn stop_auth_invalidation<'run>(&'run self, sync: SyncRef<'run>) -> StepUnit<'run>;
    fn deregister_heartbeat<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run>;
    fn flush_gateway_requests<'run>(
        &'run self,
        db: Db<'run>,
        acc: GatewayRef<'run>,
    ) -> StepUnit<'run>;
    fn disconnect_database<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run>;
    fn drain_post_call_redis_batches(&self) -> StepUnit<'_>;
    fn disconnect_response_cache<'run>(
        &'run self,
        tracker: &'run CacheWriteTracker,
        runtime: &'run CacheRuntime,
    ) -> StepUnit<'run>;
    fn close_jwt_handler(&self, handler: &JwtHandler) -> StepUnit<'_>;
    fn close_writer_client(&self) -> StepUnit<'_>;
    fn billing_metrics_shutdown<'run>(&'run self, registry: RegistryRef<'run>) -> StepUnit<'run>;
    fn flush_langfuse(&self) -> StepFuture<'_, Option<bool>>;
}
