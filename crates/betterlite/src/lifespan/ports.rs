use std::future;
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
use betterlite_server::proxy_logging::startup::startup_event;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::router_views::RouterViews;
use betterlite_server::server::component::serve_component;
use betterlite_server::server::error::ChatSetupError;
use betterlite_server::server::filter::ComponentRoutes;
use betterlite_server::server::inputs::StartupOutputs;
use betterlite_server::server::{self, ServerError};
use betterlite_server::shared_ports::cache::{CacheAttachTargets, CacheRuntime};
use betterlite_server::spend::{runtime::SpendRuntime, startup::SpendProducerHandle};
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

pub mod shutdown_step;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentGrantMigration {
    pub rewritten: usize,
    pub missed: usize,
}

#[derive(Debug, Error)]
pub enum ServeError {
    #[error("the deployment picker could not be seeded from the OS")]
    Random,
    #[error("failed to set up chat completions: {0}")]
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

pub struct DatabaseSetupInputs<'run> {
    pub config: &'run Config,
    pub env: &'run Env,
    pub lookup: &'run SecretLookup,
    pub reporter: Arc<dyn HealthFailureReporter>,
    pub state: Arc<ProxyState>,
    pub availability: Arc<Availability>,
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

// what the server takes over from start
pub struct ServeApp {
    pub config: Config,
    pub chat: ChatExecutor,
    pub startup: StartupOutputs,
}

pub trait ProxyServe: Send + Sync {
    fn run<'serve>(
        &'serve self,
        app: ServeApp,
        environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
    ) -> BoxFuture<'serve, Result<(), ServeError>>;
}

pub struct RealProxyServe;

impl ProxyServe for RealProxyServe {
    #[cfg_attr(test, mutants::skip)]
    fn run<'serve>(
        &'serve self,
        app: ServeApp,
        _environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        let inputs = app.inputs(address);
        Box::pin(async move { Ok(server::run(inputs).await?) })
    }
}

// a gateway or backend component: the proxy's lifespan around the server with its own path lists
pub struct ComponentServe {
    pub routes: ComponentRoutes,
}

impl ProxyServe for ComponentServe {
    #[cfg_attr(test, mutants::skip)]
    fn run<'serve>(
        &'serve self,
        app: ServeApp,
        _environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        let inputs = app.inputs(address);
        Box::pin(async move { Ok(serve_component(inputs, self.routes).await?) })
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
    fn startup_event<'run>(
        &'run self,
        logging: &'run ProxyLogging,
        router: Arc<RouterHandle>,
        usage_redis: Option<Arc<RedisCache>>,
    ) -> StepUnit<'run> {
        let views = Arc::new(RouterViews { handle: router });
        let started = startup_event(logging, Some(views), usage_redis);
        Box::pin(future::ready(
            started.map_err(|error| StepError::new("startup_event", error)),
        ))
    }
    fn coordination_settings(&self, config: &Config) -> StepResult<CoordinationGeneralSettings>;
    fn max_budget(&self, config: &Config) -> Decimal;
    fn database_setup<'run>(
        &'run self,
        inputs: DatabaseSetupInputs<'run>,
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
