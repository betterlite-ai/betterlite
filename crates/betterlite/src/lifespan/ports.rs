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
pub type Db<'a> = &'a DatabaseHandle;
pub type Job<'a> = &'a mut ModelInfoRefresh;
pub type SchedRef<'a> = Option<&'a mut ProxyScheduler>;
pub type RuntimeRef<'a> = Option<&'a Arc<SpendRuntime>>;
pub type SyncRef<'a> = Option<&'a Arc<DeploymentSync>>;
pub type ProducerRef<'a> = Option<&'a SpendProducerHandle>;
pub type GatewayRef<'a> = &'a GatewayRequestAccumulator;
pub type RegistryRef<'a> = Option<&'a Arc<ActiveRecorderRegistry>>;
pub type StepResult<T> = Result<T, StepError>;
pub type StepFuture<'a, T> = BoxFuture<'a, StepResult<T>>;
pub type StepUnit<'a> = StepFuture<'a, ()>;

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
    fn database_setup<'a>(
        &'a self,
        config: &'a Config,
        env: &'a Env,
        lookup: &'a SecretLookup,
        reporter: Arc<dyn HealthFailureReporter>,
    ) -> StepFuture<'a, Option<OpenDatabase>>;
    fn migrations<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a>;
    fn password_migration<'a>(&'a self, db: Db<'a>) -> StepFuture<'a, String>;
    fn agent_grant_migration<'a>(
        &'a self,
        db: Db<'a>,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'a, AgentGrantMigration>;
    fn select_usage_redis<'a>(
        &'a self,
        db: Option<Db<'a>>,
        cfg: &'a Config,
        env: &'a Env,
        lookup: &'a SecretLookup,
    ) -> StepFuture<'a, Option<Arc<RedisCache>>>;
    fn build_buffer_redis<'a>(
        &'a self,
        usage_redis: Option<&'a Arc<RedisCache>>,
        cfg: &'a Config,
        env: &'a Env,
    ) -> StepFuture<'a, Option<Arc<RedisCache>>>;
    fn jwt_auth<'a>(
        &'a self,
        cache: &'a Arc<GatewayAuthCache>,
        cfg: &'a Config,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'a, JwtHandler>;
    fn install_cli_model<'m>(&'m self, model: &'m CliModelConfig) -> StepFuture<'m, ()>;
    fn prompt_injection<'a>(&'a self, cfg: &'a Config) -> StepUnit<'a>;
    fn proxy_budget<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a>;
    fn warm_spend<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a>;
    fn register_jobs(&self, inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs>;
    fn default_team_budgets<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a>;
    fn ui_settings<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a>;
    fn background_health_checks<'a>(&'a self, db: Option<Db<'a>>, cfg: &'a Config) -> StepUnit<'a>;
    fn adaptive_router_flusher(&self) -> StepUnit<'_>;
    fn model_info_refresh<'a>(
        &'a self,
        cfg: &'a Config,
        env: &'a Env,
    ) -> StepFuture<'a, ModelInfoRefresh>;
    fn roi_scheduled_sync<'a>(&'a self, db: Db<'a>, cfg: &'a Config) -> StepUnit<'a>;
    fn start_tracing(&self) -> StepFuture<'_, Option<Box<dyn TracingSession>>>;
}

pub trait ShutdownSteps: Send + Sync {
    fn remove_model_info_job<'a>(&'a self, job: Job<'a>, scheduler: SchedRef<'a>) -> StepUnit<'a>;
    fn pause_scheduled_jobs<'a>(&'a self, scheduler: SchedRef<'a>) -> StepUnit<'a>;
    fn start_shutdown<'a>(&'a self, state: &'a ShutdownState) -> StepUnit<'a>;
    fn wait_for_drain<'a>(&'a self, state: &'a ShutdownState) -> StepUnit<'a>;
    fn stop_token_refresh<'a>(&'a self, running: &'a mut Running) -> StepUnit<'a>;
    fn stop_health_watchdog<'a>(&'a self, lifecycle: &'a DatabaseLifecycle) -> StepUnit<'a>;
    fn stop_view_setup(&self) -> StepUnit<'_>;
    fn drain_spend_producer<'a>(&'a self, producer: ProducerRef<'a>) -> StepUnit<'a>;
    fn stop_in_flight_jobs<'a>(&'a self, scheduler: SchedRef<'a>, env: &'a Env) -> StepUnit<'a>;
    fn flush_spend_counters<'a>(&'a self, runtime: RuntimeRef<'a>) -> StepUnit<'a>;
    fn drain_spend_logs<'a>(&'a self, runtime: RuntimeRef<'a>) -> StepUnit<'a>;
    fn stop_config_sync<'a>(&'a self, sync: SyncRef<'a>) -> StepUnit<'a>;
    fn stop_auth_invalidation<'a>(&'a self, sync: SyncRef<'a>) -> StepUnit<'a>;
    fn deregister_heartbeat<'a>(&'a self, running: &'a mut Running) -> StepUnit<'a>;
    fn flush_gateway_requests<'a>(&'a self, db: Db<'a>, acc: GatewayRef<'a>) -> StepUnit<'a>;
    fn disconnect_database<'a>(&'a self, running: &'a mut Running) -> StepUnit<'a>;
    fn drain_post_call_redis_batches(&self) -> StepUnit<'_>;
    fn disconnect_response_cache<'a>(
        &'a self,
        tracker: &'a CacheWriteTracker,
        runtime: Option<&'a Arc<CacheRuntime>>,
    ) -> StepUnit<'a>;
    fn close_jwt_handler(&self, handler: &JwtHandler) -> StepUnit<'_>;
    fn close_writer_client(&self) -> StepUnit<'_>;
    fn billing_metrics_shutdown<'a>(&'a self, registry: RegistryRef<'a>) -> StepUnit<'a>;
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
