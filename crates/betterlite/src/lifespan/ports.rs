use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::types::Config;
use betterlite_db::db_lifecycle::HealthFailureReporter;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::error::ChatSetupError;
use betterlite_server::server::{self, ServerError};
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server::spend::runtime::SpendRuntime;
use betterlite_server::spend::startup::SpendProducerHandle;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::database_startup::native::Running;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use rust_decimal::Decimal;
use thiserror::Error;

use crate::background_jobs::{BackgroundJobInputs, ModelInfoRefresh, RegisteredJobs};
use crate::deployment_sync::{DeploymentSync, ports::DatabaseHandle};
use crate::job_scheduler::{BoxFuture, ProxyScheduler};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::initialize::CliModelConfig;
use crate::startup_checks::database_steps::{OpenDatabase, lifecycle::DatabaseLifecycle};
use crate::verbose_levels::LevelPlan;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupStep {
    Migrations,
    ProxyBudget,
    WarmSpend,
    PromptInjection,
    DefaultTeamBudgets,
    UiSettings,
    BackgroundHealthChecks,
    AdaptiveRouterFlusher,
    RoiScheduledSync,
}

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

#[derive(Debug, Error)]
#[error("{step} failed: {source}")]
pub struct StepError {
    pub step: &'static str,
    #[source]
    pub source: Box<dyn Error + Send + Sync>,
}

impl StepError {
    #[must_use]
    pub fn new<S>(step: &'static str, source: S) -> Self
    where
        S: Error + Send + Sync + 'static,
    {
        Self {
            step,
            source: Box::new(source),
        }
    }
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

pub trait TracingSession: Send + Sync {
    fn close(&self) -> BoxFuture<'_, Result<(), StepError>>;
}

pub trait StartupSteps: Send + Sync {
    fn apply_verbose_levels(&self, plan: LevelPlan);
    fn coordination_settings(&self, config: &Config) -> StepResult<CoordinationGeneralSettings>;
    fn max_budget(&self, config: &Config) -> Decimal;
    fn database_setup<'run>(
        &'run self,
        config: &'run Config,
        env: &'run Env,
        lookup: &'run SecretLookup,
        reporter: Arc<dyn HealthFailureReporter>,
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
        db: Option<Db<'run>>,
        cfg: &'run Config,
        env: &'run Env,
        lookup: &'run SecretLookup,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>>;
    fn build_buffer_redis<'run>(
        &'run self,
        usage_redis: Option<&'run Arc<RedisCache>>,
        cfg: &'run Config,
        env: &'run Env,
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
    fn warm_spend<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run>;
    fn register_jobs(&self, inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs>;
    fn default_team_budgets<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run>;
    fn ui_settings<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run>;
    fn background_health_checks<'run>(
        &'run self,
        db: Option<Db<'run>>,
        cfg: &'run Config,
    ) -> StepUnit<'run>;
    fn adaptive_router_flusher(&self) -> StepUnit<'_>;
    fn model_info_refresh<'run>(
        &'run self,
        cfg: &'run Config,
        env: &'run Env,
    ) -> StepFuture<'run, ModelInfoRefresh>;
    fn roi_scheduled_sync<'run>(&'run self, db: Db<'run>, cfg: &'run Config) -> StepUnit<'run>;
    fn start_tracing(&self) -> StepFuture<'_, Option<Box<dyn TracingSession>>>;
}

pub trait ShutdownSteps: Send + Sync {
    fn remove_model_info_job<'run>(
        &'run self,
        job: Job<'run>,
        scheduler: SchedRef<'run>,
    ) -> StepUnit<'run>;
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
        runtime: Option<&'run Arc<CacheRuntime>>,
    ) -> StepUnit<'run>;
    fn close_jwt_handler(&self, handler: &JwtHandler) -> StepUnit<'_>;
    fn close_writer_client(&self) -> StepUnit<'_>;
    fn billing_metrics_shutdown<'run>(&'run self, registry: RegistryRef<'run>) -> StepUnit<'run>;
    fn flush_langfuse(&self) -> StepFuture<'_, Option<bool>>;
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
            let random = StdRng::try_from_rng(&mut SysRng).map_err(|_error| ServeError::Random)?;
            let chat = chat_executor(&config, environment, random)?;
            server::run(config, chat, address.host, address.port, python_hooks).await?;
            Ok(())
        })
    }
}
