use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_db::migration_drift::comparison::SchemaCheck;
use betterlite_db::migration_recovery::RecoveryError;
use betterlite_http::health_probe::{HealthTransport, TransportError};
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::database_startup::serving::{StartupDatabase, StartupFuture};
use betterlite_server_ops::worker_options::LaunchPlan;
use rust_decimal::Decimal;

use crate::diagnostic_commands::ProcessLauncher;
use crate::job_scheduler::BoxFuture;
use crate::lifespan::LifespanInputs;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::error::LifespanError;
use crate::lifespan::initialize::CliModelConfig;
use crate::lifespan::ports::{
    AgentGrantMigration, ProxyServe, ServeAddress, ServeError, ShutdownStep, ShutdownSteps,
    StartupStep, StartupSteps, StepError, TracingSession,
};
use crate::proxy_cli::deps::ports::{
    BackendLauncher, DatabaseStartupFactory, KmsDecryptor, LifespanRunner, MetricsProcess,
    PortError, TokenAuthApplier, XaiLogin,
};
use crate::startup_input::PortProber;
use crate::verbose_levels::LevelPlan;

#[derive(Clone, Default)]
pub(crate) struct Recorder {
    entries: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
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
    fn launch(&self, plan: LaunchPlan) -> BoxFuture<'_, Result<(), PortError>> {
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
        Box::pin(async { Ok(()) })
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
    fn run(&self, inputs: LifespanInputs) -> BoxFuture<'_, Result<(), LifespanError>> {
        self.recorder.push(lifespan_line(&inputs));
        let startup = Arc::clone(&inputs.startup);
        let shutdown = Arc::clone(&inputs.shutdown);
        let serve = Arc::clone(&inputs.serve);
        Box::pin(async move {
            startup.run(StartupStep::Migrations).await.unwrap();
            shutdown
                .run(ShutdownStep::DisconnectDatabase)
                .await
                .unwrap();
            serve
                .run(
                    inputs.config,
                    &inputs.environment,
                    ServeAddress {
                        host: &inputs.host,
                        port: inputs.port,
                    },
                    Arc::clone(&inputs.python_hooks),
                )
                .await
                .unwrap();
            Ok(())
        })
    }
}

pub(crate) struct RecordingStartup {
    pub(crate) recorder: Recorder,
}

impl StartupSteps for RecordingStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        let package = plan.package;
        let router = plan.router;
        let proxy = plan.proxy;
        self.recorder
            .push(format!("verbose {package:?} {router:?} {proxy:?}"));
    }

    fn coordination_settings(&self) -> CoordinationGeneralSettings {
        CoordinationGeneralSettings {
            coordination_redis: None,
            use_redis_transaction_buffer: None,
        }
    }

    fn max_budget(&self) -> Decimal {
        Decimal::ZERO
    }

    fn database_setup(&self) -> BoxFuture<'_, Result<bool, StepError>> {
        self.recorder.push("database_setup".to_owned());
        Box::pin(async { Ok(false) })
    }

    fn password_migration(&self) -> BoxFuture<'_, Result<String, StepError>> {
        self.recorder.push("password_migration".to_owned());
        Box::pin(async { Ok(String::new()) })
    }

    fn agent_grant_migration(&self) -> BoxFuture<'_, Result<AgentGrantMigration, StepError>> {
        self.recorder.push("agent_grant_migration".to_owned());
        Box::pin(async {
            Ok(AgentGrantMigration {
                rewritten: 0,
                missed: 0,
            })
        })
    }

    fn select_usage_redis(&self) -> BoxFuture<'_, Result<bool, StepError>> {
        self.recorder.push("select_usage_redis".to_owned());
        Box::pin(async { Ok(false) })
    }

    fn build_buffer_redis(&self) -> BoxFuture<'_, Result<bool, StepError>> {
        self.recorder.push("build_buffer_redis".to_owned());
        Box::pin(async { Ok(false) })
    }

    fn jwt_auth<'cache>(
        &'cache self,
        _cache: &'cache Arc<GatewayAuthCache>,
    ) -> BoxFuture<'cache, Result<(), StepError>> {
        self.recorder.push("jwt_auth".to_owned());
        Box::pin(async { Ok(()) })
    }

    fn install_cli_model<'model>(
        &'model self,
        model: &'model CliModelConfig,
    ) -> BoxFuture<'model, Result<(), StepError>> {
        let cli_model = &model.model;
        self.recorder.push(format!("cli model {cli_model:?}"));
        Box::pin(async { Ok(()) })
    }

    fn model_info_refresh(&self) -> BoxFuture<'_, Result<bool, StepError>> {
        self.recorder.push("model_info_refresh".to_owned());
        Box::pin(async { Ok(false) })
    }

    fn start_tracing(&self) -> BoxFuture<'_, Result<Option<Box<dyn TracingSession>>, StepError>> {
        self.recorder.push("start_tracing".to_owned());
        Box::pin(async { Ok(None) })
    }

    fn run(&self, step: StartupStep) -> BoxFuture<'_, Result<(), StepError>> {
        self.recorder.push(format!("startup {step:?}"));
        Box::pin(async { Ok(()) })
    }
}

pub(crate) struct RecordingShutdown {
    pub(crate) recorder: Recorder,
}

impl ShutdownSteps for RecordingShutdown {
    fn run(&self, step: ShutdownStep) -> BoxFuture<'_, Result<(), StepError>> {
        self.recorder.push(format!("shutdown {step:?}"));
        Box::pin(async { Ok(()) })
    }

    fn flush_langfuse(&self) -> BoxFuture<'_, Result<Option<bool>, StepError>> {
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
        config: Config,
        _environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
        _python_hooks: Arc<PythonHooks>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        let ServeAddress { host, port } = address;
        self.recorder.push(format!(
            "serve {host}:{port} models={}",
            config.model_list.len()
        ));
        Box::pin(async { Ok(()) })
    }
}
