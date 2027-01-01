use std::collections::BTreeMap;
use std::future::ready;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::migration_drift::comparison::SchemaCheck;
use betterlite_db::migration_recovery::RecoveryError;
use betterlite_http::health_probe::{HealthTransport, TransportError};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::app::admin::roi::RoiSlot;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::inputs::StartupOutputs;
use betterlite_server::server::listener::ListenerOptions;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server::spend::runtime::SpendRuntime;
use betterlite_server::spend::startup::SpendProducerHandle;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::database_startup::serving::{StartupDatabase, StartupFuture};
use betterlite_server_ops::worker_options::LaunchPlan;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rust_decimal::Decimal;
use std::sync::RwLock;
use tokio::sync::Mutex as AsyncMutex;

use crate::background_jobs::ports::WorkerHeartbeat;
use crate::background_jobs::{BackgroundJobInputs, ModelInfoRefresh, RegisteredJobs};
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::diagnostic_commands::ProcessLauncher;
use crate::job_scheduler::{BoxFuture, ProxyScheduler};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::initialize::CliModelConfig;
use crate::lifespan::ports::{
    AgentGrantMigration, DatabaseSetupInputs, ModelInfoRefreshRequest, ProxyServe, ServeAddress,
    ServeApp, ServeError, ShutdownSteps, StartupSteps, StepFuture, TraceStep, UsageRedisInputs,
};
use crate::lifespan::{LifespanInputs, ProxyLifespanInputs};
use crate::proxy_cli::deps::ports::{
    BackendLauncher, DatabaseStartupFactory, KmsDecryptor, LifespanRunner, MetricsProcess,
    PortError, TokenAuthApplier, XaiLogin,
};
use crate::proxy_cli::error::RunError;
use crate::startup_checks::database_steps::OpenDatabase;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;
use crate::startup_input::PortProber;
use crate::verbose_levels::LevelPlan;

macro_rules! no_redis_startup_method {
    ($name:ident, $($argument:ident: $type:ty),*) => {
        fn $name<'run>(
            &'run self,
            $($argument: $type),*
        ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
            self.no_redis(stringify!($name))
        }
    };
}

#[derive(Clone, Default)]
pub(crate) struct Recorder {
    entries: Arc<Mutex<Vec<String>>>,
    listeners: Arc<Mutex<Vec<ListenerOptions>>>,
}

impl Recorder {
    pub(crate) fn listeners(&self) -> Vec<ListenerOptions> {
        self.listeners.lock().unwrap().clone()
    }

    pub(crate) fn push(&self, entry: String) {
        self.entries.lock().unwrap().push(entry);
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.entries.lock().unwrap().clone()
    }
}

pub(crate) struct RecordingProber {
    pub(crate) busy: bool,
    pub(crate) recorder: Recorder,
}

impl PortProber for RecordingProber {
    fn in_use(&self, port: u16) -> bool {
        self.recorder.push(format!("probe {port}"));
        self.busy
    }
}

pub(crate) struct RecordingHealth {
    pub(crate) body: String,
    pub(crate) recorder: Recorder,
}

impl HealthTransport for RecordingHealth {
    fn get(&self, url: &str) -> Result<String, TransportError> {
        self.recorder.push(format!("GET {url}"));
        Ok(self.body.clone())
    }
}

pub(crate) struct RecordingProcesses {
    pub(crate) recorder: Recorder,
}

impl ProcessLauncher for RecordingProcesses {
    fn spawn_silent(&self, program: &str, args: &[&str]) -> Result<(), io::Error> {
        self.recorder
            .push(format!("spawn {program} {}", args.join(" ")));
        Ok(())
    }
}

pub(crate) struct RecordingXaiLogin {
    pub(crate) auth_file: PathBuf,
    pub(crate) expires_at: Option<i64>,
    pub(crate) recorder: Recorder,
}

impl XaiLogin for RecordingXaiLogin {
    fn login(&self) -> BoxFuture<'_, Result<(PathBuf, Option<i64>), PortError>> {
        self.recorder.push("xai login".to_owned());
        let auth_file = self.auth_file.clone();
        let expires_at = self.expires_at;
        Box::pin(async move { Ok((auth_file, expires_at)) })
    }
}

pub(crate) struct RecordingKms {
    pub(crate) decrypted: BTreeMap<String, String>,
    pub(crate) recorder: Recorder,
}

impl KmsDecryptor for RecordingKms {
    fn decrypt<'environment>(
        &'environment self,
        environment: &'environment BTreeMap<String, String>,
    ) -> BoxFuture<'environment, Result<BTreeMap<String, String>, PortError>> {
        self.recorder.push(format!("kms {}", environment.len()));
        let decrypted = self.decrypted.clone();
        Box::pin(async move { Ok(decrypted) })
    }
}

pub(crate) struct RecordingTokens {
    pub(crate) writer_url: String,
    pub(crate) recorder: Recorder,
}

impl TokenAuthApplier for RecordingTokens {
    fn apply(
        &self,
        environment: &mut BTreeMap<String, String>,
        toggles: TokenToggles,
    ) -> Result<(), PortError> {
        let iam = toggles.iam_token_db_auth;
        let azure = toggles.azure_postgresql_auth;
        self.recorder
            .push(format!("tokens iam={iam} azure={azure}"));
        environment.insert("DATABASE_URL".to_owned(), self.writer_url.clone());
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum MigrationOutcome {
    Ok,
    Unrecoverable,
    Exhausted,
}

pub(crate) struct FakeDatabase {
    pub(crate) build_succeeds: bool,
    pub(crate) outcome: MigrationOutcome,
    pub(crate) recorder: Recorder,
}

impl StartupDatabase for FakeDatabase {
    fn check(&self) -> StartupFuture<'_, SchemaCheck> {
        self.recorder.push("check".to_owned());
        Box::pin(async { SchemaCheck::InSync })
    }

    fn migrate(&self) -> StartupFuture<'_, Result<(), RecoveryError>> {
        self.recorder.push("migrate".to_owned());
        let outcome = self.outcome;
        Box::pin(async move {
            match outcome {
                MigrationOutcome::Ok => Ok(()),
                MigrationOutcome::Unrecoverable => Err(RecoveryError::DbPushRequested),
                MigrationOutcome::Exhausted => Err(RecoveryError::AttemptsExhausted {
                    message: "the migration retries ran out".to_owned(),
                }),
            }
        })
    }

    fn build_indexes(&self) -> StartupFuture<'_, bool> {
        self.recorder.push("build_indexes".to_owned());
        let succeeds = self.build_succeeds;
        Box::pin(async move { succeeds })
    }
}

pub(crate) struct RecordingDatabaseFactory {
    pub(crate) database: Arc<FakeDatabase>,
    pub(crate) recorder: Recorder,
}

impl DatabaseStartupFactory for RecordingDatabaseFactory {
    fn build(&self, settings: StartupSettings) -> Result<Arc<dyn StartupDatabase>, PortError> {
        let updates = settings.updates_enabled.0;
        let v2 = settings.use_v2_migration_resolver.0;
        let push = settings.use_prisma_db_push.0;
        self.recorder
            .push(format!("build updates={updates} v2={v2} push={push}"));
        let database: Arc<dyn StartupDatabase> = Arc::<FakeDatabase>::clone(&self.database);
        Ok(database)
    }
}

pub(crate) struct RecordingMetrics {
    pub(crate) pid: u32,
    pub(crate) recorder: Recorder,
}

impl MetricsProcess for RecordingMetrics {
    fn spawn(&self, host: &str, port: u16, directory: &Path) -> Result<u32, io::Error> {
        self.recorder
            .push(format!("metrics {host}:{port} {}", directory.display()));
        Ok(self.pid)
    }
}

pub(crate) struct RecordingBackends {
    pub(crate) recorder: Recorder,
}

impl BackendLauncher for RecordingBackends {
    fn launch(
        &self,
        plan: LaunchPlan,
        inputs: ProxyLifespanInputs,
        runner: Arc<dyn LifespanRunner>,
    ) -> BoxFuture<'_, Result<(), RunError>> {
        let backend = plan.backend;
        let bind = plan.bind;
        let workers = plan.workers;
        let tls = plan.tls.enabled;
        let metrics = plan.metrics_message;
        let runtime = plan.runtime_threads;
        let requests = plan.max_requests;
        self.recorder.push(format!(
            "backend {backend:?} bind={bind} workers={workers} tls={tls} metrics={metrics:?} runtime={runtime:?} requests={requests:?}"
        ));
        Box::pin(async move { runner.run(inputs).await.map_err(RunError::from) })
    }
}

pub(crate) struct RecordingRunner {
    pub(crate) recorder: Recorder,
}

fn lifespan_line(inputs: &LifespanInputs) -> String {
    let workers = inputs
        .environment
        .get("NUM_WORKERS")
        .cloned()
        .unwrap_or_default();
    let directory = inputs
        .environment
        .get("PROMETHEUS_MULTIPROC_DIR")
        .cloned()
        .unwrap_or_default();
    let settings = &inputs.config.sections.worker_options_reload.worker_options;
    let keepalive = settings.timeout_keep_alive;
    let healthcheck = settings.timeout_worker_healthcheck;
    let requests = settings.limit_max_requests;
    let jitter = settings.limit_max_requests_jitter;
    let models = inputs.config.model_list.len();
    let host = &inputs.host;
    let port = inputs.port;
    format!(
        "lifespan {host}:{port} workers={workers} keepalive={keepalive:?} healthcheck={healthcheck:?} requests={requests:?} jitter={jitter:?} directory={directory} models={models}"
    )
}

impl LifespanRunner for RecordingRunner {
    fn run(&self, request: ProxyLifespanInputs) -> BoxFuture<'_, Result<(), LifespanError>> {
        let inputs = request.lifecycle;
        self.recorder.push(lifespan_line(&inputs));
        let startup = Arc::clone(&inputs.startup);
        let shutdown = Arc::clone(&inputs.shutdown);
        let serve = Arc::clone(&inputs.serve);
        Box::pin(async move {
            startup.adaptive_router_flusher().await.unwrap();
            shutdown.stop_view_setup().await.unwrap();
            let random = StdRng::seed_from_u64(0_u64);
            let chat = chat_executor(&inputs.config, &inputs.environment, random).unwrap();
            let mut outputs = StartupOutputs::in_memory(&chat.model_cost).unwrap();
            outputs.python_hooks = Arc::clone(&inputs.python_hooks);
            let app = ServeApp {
                listener: request.listener,
                config: inputs.config,
                chat,
                startup: outputs,
            };
            let address = ServeAddress {
                host: &inputs.host,
                port: inputs.port,
            };
            serve.run(app, &inputs.environment, address).await.unwrap();
            Ok(())
        })
    }
}

pub(crate) struct RecordingStartup {
    pub(crate) recorder: Recorder,
}

impl RecordingStartup {
    fn record_step(&self, step: &str) -> BoxFuture<'_, Result<(), StepError>> {
        self.recorder.push(format!("startup {step}"));
        Box::pin(async { Ok(()) })
    }

    fn no_redis<'run>(&'run self, step: &str) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        self.recorder.push(step.to_owned());
        Box::pin(ready(Ok::<Option<Arc<RedisCache>>, StepError>(None)))
    }
}

impl StartupSteps for RecordingStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        let package = plan.package;
        let router = plan.router;
        let proxy = plan.proxy;
        self.recorder
            .push(format!("verbose {package:?} {router:?} {proxy:?}"));
    }

    fn coordination_settings(
        &self,
        _config: &Config,
    ) -> Result<CoordinationGeneralSettings, StepError> {
        Ok(CoordinationGeneralSettings {
            coordination_redis: None,
            use_redis_transaction_buffer: None,
        })
    }

    fn max_budget(&self, _config: &Config) -> Decimal {
        Decimal::ZERO
    }

    fn database_setup<'run>(
        &'run self,
        _inputs: DatabaseSetupInputs<'run>,
    ) -> StepFuture<'run, Option<OpenDatabase>> {
        self.recorder.push("database_setup".to_owned());
        Box::pin(async { Ok(None) })
    }

    fn migrations<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
    ) -> StepFuture<'run, ()> {
        self.record_step("Migrations")
    }

    fn password_migration<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
    ) -> StepFuture<'run, String> {
        self.recorder.push("password_migration".to_owned());
        Box::pin(async { Ok(String::new()) })
    }

    fn agent_grant_migration<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, AgentGrantMigration> {
        self.recorder.push("agent_grant_migration".to_owned());
        Box::pin(async {
            Ok(AgentGrantMigration {
                rewritten: 0,
                missed: 0,
            })
        })
    }

    no_redis_startup_method!(
        select_usage_redis,
        _inputs: UsageRedisInputs<'run>
    );

    no_redis_startup_method!(
        build_buffer_redis,
        _usage_redis: Option<&'run Arc<RedisCache>>,
        _config: &'run Config,
        _secrets: &'run LiveSecrets,
        _factory: &'run Arc<LiveClientFactory>
    );

    fn jwt_auth<'run>(
        &'run self,
        _cache: &'run Arc<GatewayAuthCache>,
        _config: &'run Config,
        _agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, JwtHandler> {
        self.recorder.push("jwt_auth".to_owned());
        Box::pin(async { Ok(JwtHandler::default()) })
    }

    fn install_cli_model<'model>(
        &'model self,
        model: &'model CliModelConfig,
    ) -> StepFuture<'model, ()> {
        let cli_model = &model.cli.user_model;
        self.recorder.push(format!("cli model {cli_model:?}"));
        Box::pin(async { Ok(()) })
    }

    fn prompt_injection<'run>(&'run self, _config: &'run Config) -> StepFuture<'run, ()> {
        self.record_step("PromptInjection")
    }

    fn proxy_budget<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
    ) -> StepFuture<'run, ()> {
        self.record_step("ProxyBudget")
    }

    fn warm_spend<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
        _cache: &'run Arc<GatewayAuthCache>,
    ) -> StepFuture<'run, ()> {
        self.record_step("WarmSpend")
    }

    fn register_jobs(&self, _inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs> {
        self.recorder.push("register_jobs".to_owned());
        Box::pin(async {
            Err(StepError::new(
                "register_jobs",
                io::Error::other("not built in this test double"),
            ))
        })
    }

    fn default_team_budgets<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
    ) -> StepFuture<'run, ()> {
        self.record_step("DefaultTeamBudgets")
    }

    fn ui_settings<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
    ) -> StepFuture<'run, SettingsStore> {
        self.recorder.push("startup UiSettings".to_owned());
        Box::pin(async { Ok(SettingsStore::from(Section::GeneralSettings)) })
    }

    fn background_health_checks<'run>(
        &'run self,
        _database: Option<&'run DatabaseHandle>,
        _config: &'run Config,
    ) -> StepFuture<'run, ()> {
        self.record_step("BackgroundHealthChecks")
    }

    fn adaptive_router_flusher(&self) -> StepFuture<'_, ()> {
        self.record_step("AdaptiveRouterFlusher")
    }

    fn model_info_refresh<'run>(
        &'run self,
        _request: ModelInfoRefreshRequest<'run>,
    ) -> StepFuture<'run, ModelInfoRefresh> {
        self.recorder.push("model_info_refresh".to_owned());
        Box::pin(async { Ok(ModelInfoRefresh::Disabled) })
    }

    fn roi_scheduled_sync<'run>(
        &'run self,
        _scheduler: &'run AsyncMutex<ProxyScheduler>,
        _roi: Arc<RoiSlot>,
    ) -> StepFuture<'run, ()> {
        self.record_step("RoiScheduledSync")
    }

    fn start_tracing<'run>(
        &'run self,
        _config: &'run Config,
        _callbacks: &'run Arc<RwLock<CallbackRegistry>>,
    ) -> TraceStep<'run> {
        self.recorder.push("start_tracing".to_owned());
        Box::pin(async { Ok(None) })
    }
}

pub(crate) struct RecordingShutdown {
    pub(crate) recorder: Recorder,
}

impl RecordingShutdown {
    fn record_step(&self, step: &str) -> BoxFuture<'_, Result<(), StepError>> {
        self.recorder.push(format!("shutdown {step}"));
        Box::pin(async { Ok(()) })
    }
}

impl ShutdownSteps for RecordingShutdown {
    fn remove_info_job<'run>(
        &'run self,
        _job: &'run mut ModelInfoRefresh,
        _scheduler: Option<&'run AsyncMutex<ProxyScheduler>>,
    ) -> StepFuture<'run, ()> {
        self.record_step("RemoveModelInfoJob")
    }

    fn pause_scheduled_jobs<'run>(
        &'run self,
        _scheduler: Option<&'run AsyncMutex<ProxyScheduler>>,
    ) -> StepFuture<'run, ()> {
        self.record_step("PauseScheduledJobs")
    }

    fn start_shutdown<'run>(&'run self, _state: &'run ShutdownState) -> StepFuture<'run, ()> {
        self.record_step("StartShutdown")
    }

    fn wait_for_drain<'run>(&'run self, _state: &'run ShutdownState) -> StepFuture<'run, ()> {
        self.record_step("WaitForDrain")
    }

    fn stop_token_refresh<'run>(&'run self, _running: &'run mut Running) -> StepFuture<'run, ()> {
        self.record_step("StopTokenRefresh")
    }

    fn stop_health_watchdog<'run>(
        &'run self,
        _lifecycle: &'run DatabaseLifecycle,
    ) -> StepFuture<'run, ()> {
        self.record_step("StopHealthWatchdog")
    }

    fn stop_view_setup(&self) -> StepFuture<'_, ()> {
        self.record_step("StopViewSetup")
    }

    fn drain_spend_producer<'run>(
        &'run self,
        _producer: Option<&'run SpendProducerHandle>,
    ) -> StepFuture<'run, ()> {
        self.record_step("DrainSpendProducer")
    }

    fn stop_in_flight_jobs<'run>(
        &'run self,
        _scheduler: Option<&'run AsyncMutex<ProxyScheduler>>,
        _environment: &'run BTreeMap<String, String>,
    ) -> StepFuture<'run, ()> {
        self.record_step("StopInFlightJobs")
    }

    fn flush_spend_counters<'run>(
        &'run self,
        _runtime: Option<&'run Arc<SpendRuntime>>,
    ) -> StepFuture<'run, ()> {
        self.record_step("FlushSpendCounters")
    }

    fn drain_spend_logs<'run>(
        &'run self,
        _runtime: Option<&'run Arc<SpendRuntime>>,
    ) -> StepFuture<'run, ()> {
        self.record_step("DrainSpendLogs")
    }

    fn stop_config_sync<'run>(
        &'run self,
        _deployment_sync: Option<&'run Arc<DeploymentSync>>,
    ) -> StepFuture<'run, ()> {
        self.record_step("StopConfigSync")
    }

    fn stop_auth_invalidation<'run>(
        &'run self,
        _deployment_sync: Option<&'run Arc<DeploymentSync>>,
    ) -> StepFuture<'run, ()> {
        self.record_step("StopAuthInvalidation")
    }

    fn deregister_heartbeat<'run>(
        &'run self,
        _heartbeat: &'run dyn WorkerHeartbeat,
    ) -> StepFuture<'run, ()> {
        self.record_step("DeregisterHeartbeat")
    }

    fn flush_gateway_requests<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _accumulator: &'run GatewayRequestAccumulator,
    ) -> StepFuture<'run, ()> {
        self.record_step("FlushGatewayRequests")
    }

    fn disconnect_database<'run>(&'run self, _running: &'run mut Running) -> StepFuture<'run, ()> {
        self.record_step("DisconnectDatabase")
    }

    fn drain_post_call_redis_batches(&self) -> StepFuture<'_, ()> {
        self.record_step("DrainPostCallRedisBatches")
    }

    fn disconnect_response_cache<'run>(
        &'run self,
        _tracker: &'run CacheWriteTracker,
        _runtime: &'run CacheRuntime,
    ) -> StepFuture<'run, ()> {
        self.record_step("DisconnectResponseCache")
    }

    fn close_jwt_handler(&self, _handler: &JwtHandler) -> StepFuture<'_, ()> {
        self.record_step("CloseJwtHandler")
    }

    fn close_writer_client(&self) -> StepFuture<'_, ()> {
        self.record_step("CloseWriterClient")
    }

    fn billing_metrics_shutdown(
        &self,
        _registry: Option<&Arc<ActiveRecorderRegistry>>,
    ) -> StepFuture<'_, ()> {
        self.record_step("BillingMetricsShutdown")
    }

    fn flush_langfuse(&self) -> StepFuture<'_, Option<bool>> {
        self.recorder.push("flush_langfuse".to_owned());
        Box::pin(async { Ok(None) })
    }
}

pub(crate) struct RecordingServe {
    pub(crate) recorder: Recorder,
}

impl ProxyServe for RecordingServe {
    fn run<'serve>(
        &'serve self,
        app: ServeApp,
        _environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        let ServeAddress { host, port } = address;
        self.recorder.listeners.lock().unwrap().push(app.listener);
        self.recorder.push(format!(
            "serve {host}:{port} models={}",
            app.config.model_list.len()
        ));
        Box::pin(async { Ok(()) })
    }
}
