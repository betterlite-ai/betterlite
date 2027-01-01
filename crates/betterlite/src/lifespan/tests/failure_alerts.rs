use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_config::types::Config;
use betterlite_db::db_lifecycle::health::HealthFailure;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::app::admin::roi::RoiSlot;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::server::listener::ListenerOptions;
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use rust_decimal::Decimal;
use std::sync::RwLock;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::yield_now;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::fakes::RecordingStartup;
use super::{Harness, LogBuffer, capture_logs};
use crate::background_jobs::{BackgroundJobInputs, ModelInfoRefresh, RegisteredJobs};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::config_load::audit::AuditInputs;
use crate::lifespan::initialize::CliModelConfig;
use crate::lifespan::ports::{
    AgentGrantMigration, DatabaseSetupInputs, ModelInfoRefreshRequest, StartupSteps, StepFuture,
    StepResult, StepUnit, TraceStep, UsageRedisInputs,
};
use crate::lifespan::{ProxyLifespanInputs, run_proxy};
use crate::startup_checks::database_steps::OpenDatabase;
use crate::verbose_levels::LevelPlan;

// alerting names sentry, and failure_handler answers it with "Missing SENTRY_DSN from environment"
const SENTRY_ALERTING: &str =
    "general_settings:\n  master_key: sk-test\n  alerting: [\"sentry\"]\n";
const SENTRY_MISSING: &str =
    "the db failure alert could not be sent: Missing SENTRY_DSN from environment";

// The recording steps, except that database_setup first reports a failed health check through its reporter
struct ReportingStartup {
    inner: RecordingStartup,
}

impl StartupSteps for ReportingStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        self.inner.apply_verbose_levels(plan);
    }

    fn configure_runtime(&self, tasks: TaskTracker, health_cancel: CancellationToken) {
        self.inner.configure_runtime(tasks, health_cancel);
    }

    fn start_audit<'run>(
        &'run self,
        inputs: AuditInputs<'run>,
    ) -> StepFuture<'run, Arc<AuditService>> {
        self.inner.start_audit(inputs)
    }

    fn startup_event<'run>(
        &'run self,
        logging: &'run ProxyLogging,
        router: Arc<RouterHandle>,
        usage_redis: Option<Arc<RedisCache>>,
    ) -> StepUnit<'run> {
        self.inner.startup_event(logging, router, usage_redis)
    }

    fn coordination_settings(&self, config: &Config) -> StepResult<CoordinationGeneralSettings> {
        self.inner.coordination_settings(config)
    }

    fn max_budget(&self, config: &Config) -> Decimal {
        self.inner.max_budget(config)
    }

    fn database_setup<'run>(
        &'run self,
        inputs: DatabaseSetupInputs<'run>,
    ) -> StepFuture<'run, Option<OpenDatabase>> {
        let reporter = Arc::clone(&inputs.reporter);
        let setup = self.inner.database_setup(inputs);
        Box::pin(async move {
            reporter
                .report(HealthFailure {
                    message: "the startup health check failed".to_owned(),
                    duration: Duration::from_millis(5_u64),
                    traceback: String::new(),
                })
                .await;
            setup.await
        })
    }

    fn migrations<'run>(&'run self, db: &'run DatabaseHandle, cfg: &'run Config) -> StepUnit<'run> {
        self.inner.migrations(db, cfg)
    }

    fn password_migration<'run>(&'run self, db: &'run DatabaseHandle) -> StepFuture<'run, String> {
        self.inner.password_migration(db)
    }

    fn agent_grant_migration<'run>(
        &'run self,
        db: &'run DatabaseHandle,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, AgentGrantMigration> {
        self.inner.agent_grant_migration(db, agents)
    }

    fn select_usage_redis<'run>(
        &'run self,
        inputs: UsageRedisInputs<'run>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        self.inner.select_usage_redis(inputs)
    }

    fn build_buffer_redis<'run>(
        &'run self,
        usage_redis: Option<&'run Arc<RedisCache>>,
        cfg: &'run Config,
        secrets: &'run LiveSecrets,
        factory: &'run Arc<LiveClientFactory>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        self.inner
            .build_buffer_redis(usage_redis, cfg, secrets, factory)
    }

    fn jwt_auth<'run>(
        &'run self,
        cache: &'run Arc<GatewayAuthCache>,
        cfg: &'run Config,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, JwtHandler> {
        self.inner.jwt_auth(cache, cfg, agents)
    }

    fn install_cli_model<'model>(
        &'model self,
        model: &'model CliModelConfig,
    ) -> StepFuture<'model, ()> {
        self.inner.install_cli_model(model)
    }

    fn prompt_injection<'run>(&'run self, cfg: &'run Config) -> StepUnit<'run> {
        self.inner.prompt_injection(cfg)
    }

    fn proxy_budget<'run>(
        &'run self,
        db: &'run DatabaseHandle,
        cfg: &'run Config,
    ) -> StepUnit<'run> {
        self.inner.proxy_budget(db, cfg)
    }

    fn warm_spend<'run>(
        &'run self,
        db: &'run DatabaseHandle,
        cfg: &'run Config,
        cache: &'run Arc<GatewayAuthCache>,
    ) -> StepUnit<'run> {
        self.inner.warm_spend(db, cfg, cache)
    }

    fn register_jobs(&self, inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs> {
        self.inner.register_jobs(inputs)
    }

    fn default_team_budgets<'run>(
        &'run self,
        db: &'run DatabaseHandle,
        cfg: &'run Config,
    ) -> StepUnit<'run> {
        self.inner.default_team_budgets(db, cfg)
    }

    fn ui_settings<'run>(
        &'run self,
        db: &'run DatabaseHandle,
        cfg: &'run Config,
    ) -> StepFuture<'run, SettingsStore> {
        self.inner.ui_settings(db, cfg)
    }

    fn background_health_checks<'run>(
        &'run self,
        db: Option<&'run DatabaseHandle>,
        cfg: &'run Config,
    ) -> StepUnit<'run> {
        self.inner.background_health_checks(db, cfg)
    }

    fn adaptive_router_flusher(&self) -> StepUnit<'_> {
        self.inner.adaptive_router_flusher()
    }

    fn model_info_refresh<'run>(
        &'run self,
        request: ModelInfoRefreshRequest<'run>,
    ) -> StepFuture<'run, ModelInfoRefresh> {
        self.inner.model_info_refresh(request)
    }

    fn roi_scheduled_sync<'run>(
        &'run self,
        scheduler: &'run AsyncMutex<ProxyScheduler>,
        roi: Arc<RoiSlot>,
    ) -> StepUnit<'run> {
        self.inner.roi_scheduled_sync(scheduler, roi)
    }

    fn start_tracing<'run>(
        &'run self,
        config: &'run Config,
        callbacks: &'run Arc<RwLock<CallbackRegistry>>,
    ) -> TraceStep<'run> {
        self.inner.start_tracing(config, callbacks)
    }
}

// load_config fills the alerts slot before _setup_prisma_client, so its startup health check alerts
#[tokio::test]
async fn the_reporter_database_setup_gets_already_alerts_with_the_configured_alerting() {
    let mut harness = Harness::new(SENTRY_ALERTING);
    harness
        .environment
        .insert("DATABASE_URL".to_owned(), "postgres://example".to_owned());
    let mut prepared = harness.prepare();
    let startup = ReportingStartup {
        inner: RecordingStartup::new(&prepared.log),
    };
    prepared.inputs.startup = Arc::new(startup);
    let (logs, _guard) = capture_logs();
    let result = Box::pin(run_proxy(ProxyLifespanInputs {
        lifecycle: prepared.inputs,
        listener: ListenerOptions::default(),
    }))
    .await;
    let logged = wait_for_sentry_missing(&logs).await;
    result.unwrap();
    let entries = prepared.log.entries();
    assert!(entries.iter().any(|entry| entry == "database_setup"));
    assert!(logged.contains(SENTRY_MISSING), "{logged}");
}

// the alert runs on the slot's tracker, so the log line can land a few polls after run_proxy returns
async fn wait_for_sentry_missing(logs: &LogBuffer) -> String {
    for _ in 0_u16..1_000_u16 {
        if logs.contents().contains(SENTRY_MISSING) {
            break;
        }
        yield_now().await;
    }
    logs.contents()
}
