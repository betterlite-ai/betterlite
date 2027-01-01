use std::future;
use std::sync::RwLock;
use std::{collections::BTreeMap, sync::Arc};

use crate::proxy_state::ProxyState;
use betterlite_auth::{agent_registry::AgentRegistry, jwt_claims::handler::JwtHandler};
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_core::model_catalog_fetch::HttpFetch;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::HealthFailureReporter;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::reload::{BundledSource, CatalogService};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::app::admin::roi::RoiSlot;
use betterlite_server::proxy_logging::startup::startup_event;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::router_views::RouterViews;
use betterlite_server::server::component::serve_component;
use betterlite_server::server::error::ChatSetupError;
use betterlite_server::server::filter::ComponentRoutes;
use betterlite_server::server::inputs::StartupOutputs;
use betterlite_server::server::listener::ListenerOptions;
use betterlite_server::server::{self, ServerError};
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSlot};
use betterlite_server::spend::startup::SpendProducerHandle;
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::{auth_cache::GatewayAuthCache, error::StepError, initialize::CliModelConfig};
use crate::background_jobs::{BackgroundJobInputs, ModelInfoRefresh, RegisteredJobs};
use crate::deployment_sync::{DeploymentSync, ports::DatabaseHandle};
use crate::job_scheduler::{BoxFuture, JobFn, ProxyScheduler};
use crate::lifespan::config_load::audit::{self, AuditInputs};
use crate::startup_checks::database_steps::{OpenDatabase, settings::StartupMasterKey};
use crate::verbose_levels::LevelPlan;

pub mod shutdown_step;
pub mod shutdown_steps;

pub(crate) use shutdown_steps::ShutdownSteps;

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
pub type SchedRef<'run> = Option<&'run AsyncMutex<ProxyScheduler>>;
pub type RuntimeRef<'run> = Option<&'run Arc<SpendRuntime>>;
pub type SyncRef<'run> = Option<&'run Arc<DeploymentSync>>;
pub type ProducerRef<'run> = Option<&'run SpendProducerHandle>;
pub type GatewayRef<'run> = &'run GatewayRequestAccumulator;
pub type RegistryRef<'run> = Option<&'run Arc<ActiveRecorderRegistry>>;
pub type StepResult<T> = Result<T, StepError>;
pub type StepFuture<'run, T> = BoxFuture<'run, StepResult<T>>;
pub type StepUnit<'run> = StepFuture<'run, ()>;
pub type TraceStep<'run> = StepFuture<'run, Option<TraceStart>>;

#[derive(Clone, Copy)]
pub struct UsageRedisInputs<'run> {
    pub db: Option<Db<'run>>,
    pub config: &'run Config,
    pub secrets: &'run LiveSecrets,
    pub previous: Option<&'run Arc<RedisCache>>,
    pub targets: Option<&'run CacheAttachTargets>,
    pub factory: &'run Arc<LiveClientFactory>,
}

pub struct DatabaseSetupInputs<'run> {
    pub config: &'run Config,
    pub env: &'run Env,
    pub lookup: &'run SecretLookup,
    pub master_key: StartupMasterKey<'run>,
    pub reporter: Arc<dyn HealthFailureReporter>,
    pub state: Arc<ProxyState>,
    pub availability: Arc<Availability>,
}

pub struct ModelInfoRefreshRequest<'run> {
    pub config: &'run Config,
    pub env: &'run Env,
    pub refresh: Option<JobFn>,
    pub scheduler: SchedRef<'run>,
    pub general_settings: SettingsStore,
}

#[derive(Clone, Copy)]
pub struct ServeAddress<'serve> {
    pub host: &'serve str,
    pub port: u16,
}

// what the server takes over from start
pub struct ServeApp {
    pub listener: ListenerOptions,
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

pub struct TraceStart {
    pub session: Box<dyn TracingSession>,
    pub receiver: Arc<dyn TraceRuntime>,
}

pub trait TracingSession: Send + Sync {
    fn close(self: Box<Self>) -> StepUnit<'static>;
}

pub trait StartupSteps: Send + Sync {
    fn apply_verbose_levels(&self, plan: LevelPlan);
    fn configure_timezones<'run>(&'run self, _config: &'run Config) -> StepUnit<'run> {
        Box::pin(async { Ok(()) })
    }
    fn timezones(&self) -> TimeZoneDatabase {
        TimeZoneDatabase::bundled()
    }
    // the slot start installs the spend runtime into; production shares it with stop's spend ports
    fn spend_runtime(&self) -> SpendRuntimeSlot {
        SpendRuntimeSlot::default()
    }
    fn configure_runtime(&self, _tasks: TaskTracker, _health_cancel: CancellationToken) {}
    // the bundled map with a Local provenance and no fetch; ProductionStartup runs LiteLLM's import-time load instead
    fn seed_cost_map<'run>(
        &'run self,
        service: &'run Arc<CatalogService>,
        _fetch: &'run Arc<HttpFetch>,
    ) -> StepUnit<'run> {
        let _seeded = service.adopt_bundled(BundledSource::Local, (service.clock)());
        Box::pin(future::ready(Ok(())))
    }
    fn start_audit<'run>(
        &'run self,
        inputs: AuditInputs<'run>,
    ) -> StepFuture<'run, Arc<AuditService>> {
        Box::pin(async move {
            audit::start_audit(inputs)
                .await
                .map_err(|error| StepError::new("start_audit", error))
        })
    }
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
        secrets: &'run LiveSecrets,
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
    // register_scheduled_sync: proxy_startup_event adds it only with a scheduler and a database
    fn roi_scheduled_sync<'run>(
        &'run self,
        scheduler: &'run AsyncMutex<ProxyScheduler>,
        roi: Arc<RoiSlot>,
    ) -> StepUnit<'run>;
    fn start_tracing<'run>(
        &'run self,
        config: &'run Config,
        callbacks: &'run Arc<RwLock<CallbackRegistry>>,
    ) -> TraceStep<'run>;
}
