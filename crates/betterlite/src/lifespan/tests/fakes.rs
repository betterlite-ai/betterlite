use betterlite_server::app::callbacks::telemetry::fixtures::CountingReceiver;
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::io;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_db::db_lifecycle::HealthFailureReporter;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::app::admin::roi::RoiSlot;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSlot};
use betterlite_server::spend::startup::SpendProducerHandle;
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::database_startup::native::Running;
use rust_decimal::Decimal;
use std::sync::RwLock;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::background_jobs::ports::WorkerHeartbeat;
use crate::background_jobs::{BackgroundJobInputs, ModelInfoRefresh, RegisteredJobs};
use crate::db_config_overlay::environ::Workers;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::{BoxFuture, ProxyScheduler};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::config_load::audit::{self, AuditInputs};
use crate::lifespan::initialize::CliModelConfig;
use crate::startup_checks::database_steps::OpenDatabase;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;
use crate::verbose_levels::LevelPlan;

use betterlite_postgres_fixture::connection::PostgresFixture;

use super::super::error::StepError;
use super::super::ports::shutdown_step::ShutdownStep;
use super::super::ports::{
    AgentGrantMigration, DatabaseSetupInputs, ModelInfoRefreshRequest, ShutdownSteps, StartupSteps,
    StepFuture, StepUnit, TraceStart, TracingSession, UsageRedisInputs,
};
use super::handoff_support::{address, address_of, registered_jobs};
use super::support;
use super::{Answer, GrantAnswer, Langfuse, Log};

// every start hands stop its deployment sync, so the subscriber steps log this only when one went missing
const WITHOUT_DEPLOYMENT_SYNC: &str = "subscriber stop without a deployment sync";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StartupStep {
    Migrations,
    BackgroundJobs,
    ProxyBudget,
    WarmSpend,
    PromptInjection,
    DefaultTeamBudgets,
    UiSettings,
    BackgroundHealthChecks,
    AdaptiveRouterFlusher,
    RoiScheduledSync,
}

fn recorded_step(failed: bool, owner: &'static str) -> Result<(), StepError> {
    if failed {
        return Err(StepError::new(owner, io::Error::other("step failed")));
    }
    Ok(())
}

fn password_result(failure: Option<&'static str>) -> Result<String, StepError> {
    let Some(message) = failure else {
        return Ok("2 passwords migrated".to_owned());
    };
    Err(StepError::new(
        "password_migration",
        io::Error::other(message),
    ))
}

async fn redis_answer(answer: Answer) -> Result<Option<Arc<RedisCache>>, StepError> {
    if answer.is_yes() {
        return Ok(Some(Arc::new(support::dead_redis().await)));
    }
    Ok(None)
}

fn model_info_answer(answer: Answer) -> ModelInfoRefresh {
    if answer.is_yes() {
        return ModelInfoRefresh::Proxy;
    }
    ModelInfoRefresh::Disabled
}

fn grant_outcome(answer: Option<GrantAnswer>) -> Result<AgentGrantMigration, StepError> {
    match answer {
        Some(GrantAnswer::Rows(rows)) => Ok(rows),
        Some(GrantAnswer::Failed) => Err(StepError::new(
            "agent_grant_migration",
            io::Error::other("registry unavailable"),
        )),
        None => Ok(AgentGrantMigration {
            rewritten: 0,
            missed: 0,
        }),
    }
}

struct FakeTracing {
    log: Log,
    closes: Answer,
}

impl TracingSession for FakeTracing {
    fn close(self: Box<Self>) -> StepUnit<'static> {
        self.log.push("tracing_close");
        Box::pin(async move { self.closes.require("tracing close", "client stopped") })
    }
}

pub(super) struct RecordingStartup {
    pub(super) log: Log,
    pub(super) pointers: Log,
    pub(super) database: Answer,
    pub(super) model_info: Answer,
    pub(super) usage_redis: Answer,
    pub(super) buffer_redis: Answer,
    pub(super) receiver: Arc<dyn TraceRuntime>,
    pub(super) tracing: Answer,
    pub(super) tracing_close: Answer,
    pub(super) budget: Decimal,
    pub(super) buffer_flag: Option<BoolOrText>,
    pub(super) steps_that_fail: Mutex<Vec<StartupStep>>,
    pub(super) password_error: Mutex<Option<&'static str>>,
    pub(super) grants: Mutex<VecDeque<GrantAnswer>>,
    pub(super) track_worker_task: bool,
    pub(super) opened_store: Mutex<Option<Arc<PostgresStore>>>,
    pub(super) audit_token: Mutex<Option<CancellationToken>>,
    pub(super) job_inputs: Mutex<Option<BackgroundJobInputs>>,
    fixtures: Mutex<Vec<PostgresFixture>>,
}

impl RecordingStartup {
    pub(super) fn new(log: &Log) -> Self {
        Self {
            log: log.clone(),
            pointers: Log::default(),
            database: Answer::No,
            model_info: Answer::No,
            usage_redis: Answer::No,
            buffer_redis: Answer::No,
            receiver: Arc::new(CountingReceiver::default()),
            tracing: Answer::No,
            tracing_close: Answer::Yes,
            budget: Decimal::ZERO,
            buffer_flag: None,
            steps_that_fail: Mutex::new(Vec::new()),
            password_error: Mutex::new(None),
            grants: Mutex::new(VecDeque::new()),
            track_worker_task: false,
            opened_store: Mutex::new(None),
            audit_token: Mutex::new(None),
            job_inputs: Mutex::new(None),
            fixtures: Mutex::new(Vec::new()),
        }
    }

    fn log_step(&self, step: StartupStep) -> BoxFuture<'_, Result<(), StepError>> {
        self.log.push(&format!("step {step:?}"));
        let fails = self
            .steps_that_fail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&step);
        Box::pin(async move { recorded_step(fails, "startup step") })
    }

    fn point(&self, name: &str, location: usize) {
        self.pointers.push(&format!("{name} {location}"));
    }

    fn next_grant(&self) -> Option<GrantAnswer> {
        self.grants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    async fn open_recording_database(
        &self,
        config: &Config,
        environment: &BTreeMap<String, String>,
        reporter: Arc<dyn HealthFailureReporter>,
    ) -> Result<Option<OpenDatabase>, StepError> {
        if !self.database.is_yes() {
            return Ok(None);
        }
        let opened = support::open_database(config, environment, reporter).await?;
        self.fixtures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(opened.fixture);
        let store = Some(Arc::clone(&opened.database.handle.store));
        *self
            .opened_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = store;
        Ok(Some(opened.database))
    }

    pub(super) async fn close_fixtures(&self) -> Result<(), StepError> {
        let fixtures = take(&mut *self.fixtures.lock().unwrap_or_else(PoisonError::into_inner));
        let mut first = None;
        for fixture in fixtures {
            if let Err(error) = fixture.close_async().await
                && first.is_none()
            {
                first = Some(StepError::new("fixture_cleanup", error));
            }
        }
        first.map_or(Ok(()), Err)
    }

    fn redis_step(
        &self,
        label: &'static str,
        answer: Answer,
    ) -> StepFuture<'_, Option<Arc<RedisCache>>> {
        self.log.push(label);
        Box::pin(redis_answer(answer))
    }
}

impl StartupSteps for RecordingStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        let package = plan.package;
        self.log.push(&format!("apply_verbose_levels {package:?}"));
    }

    fn spend_runtime(&self) -> SpendRuntimeSlot {
        let slot = SpendRuntimeSlot::default();
        self.point("spend_runtime", address(&slot));
        slot
    }

    fn configure_runtime(&self, tasks: TaskTracker, health_cancel: CancellationToken) {
        if !self.track_worker_task {
            return;
        }
        let log = self.log.clone();
        let _handle = tasks.spawn(async move {
            health_cancel.cancelled().await;
            log.push("tracked_task_stopped");
        });
    }

    fn start_audit<'run>(
        &'run self,
        inputs: AuditInputs<'run>,
    ) -> StepFuture<'run, Arc<AuditService>> {
        self.log.push("start_audit");
        self.point("start_audit store_slot", address(&inputs.store_slot));
        self.point("start_audit secrets", address(&inputs.secrets));
        self.point("start_audit hooks", address_of(inputs.python_hooks));
        let token = inputs.shutdown.clone();
        *self
            .audit_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(token.clone());
        let log = self.log.clone();
        let _handle = inputs.tasks.spawn(async move {
            token.cancelled().await;
            log.push("audit_token_cancelled");
        });
        Box::pin(async move {
            let service = audit::start_audit(inputs)
                .await
                .map_err(|error| StepError::new("start_audit", error))?;
            self.point("start_audit service", address(&service));
            Ok(service)
        })
    }

    fn startup_event<'run>(
        &'run self,
        logging: &'run ProxyLogging,
        router: Arc<RouterHandle>,
        usage_redis: Option<Arc<RedisCache>>,
    ) -> StepUnit<'run> {
        self.log.push("startup_event");
        self.point("startup_event logging", address_of(logging));
        self.point("startup_event router", address(&router));
        if let Some(redis) = &usage_redis {
            self.point("startup_event redis", address(redis));
        }
        Box::pin(async { Ok(()) })
    }

    fn coordination_settings(
        &self,
        _config: &Config,
    ) -> Result<CoordinationGeneralSettings, StepError> {
        Ok(CoordinationGeneralSettings {
            coordination_redis: None,
            use_redis_transaction_buffer: self.buffer_flag.clone(),
        })
    }

    fn max_budget(&self, _config: &Config) -> Decimal {
        self.budget
    }

    fn database_setup<'run>(
        &'run self,
        inputs: DatabaseSetupInputs<'run>,
    ) -> StepFuture<'run, Option<OpenDatabase>> {
        self.log.push("database_setup");
        self.point("database_setup reporter", address(&inputs.reporter));
        self.point("database_setup state", address(&inputs.state));
        self.point("database_setup availability", address(&inputs.availability));
        self.point("database_setup lookup", address_of(inputs.lookup));
        let DatabaseSetupInputs {
            config,
            env,
            reporter,
            ..
        } = inputs;
        Box::pin(self.open_recording_database(config, env, reporter))
    }

    fn migrations<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.log_step(StartupStep::Migrations)
    }

    fn password_migration<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
    ) -> StepFuture<'run, String> {
        self.log.push("password_migration");
        let failure = *self
            .password_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Box::pin(async move { password_result(failure) })
    }

    fn agent_grant_migration<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        agents: Arc<AgentRegistry>,
    ) -> StepFuture<'run, AgentGrantMigration> {
        self.log.push("agent_grant_migration");
        self.point("grant_registry", address(&agents));
        self.point("grant_agent_count", agents.get_agent_list(None).len());
        let outcome = grant_outcome(self.next_grant());
        Box::pin(async move { outcome })
    }

    fn select_usage_redis<'run>(
        &'run self,
        inputs: UsageRedisInputs<'run>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        let usage = self.usage_redis;
        self.log.push("select_usage_redis");
        self.point("select_usage_redis factory", address(inputs.factory));
        if let Some(targets) = inputs.targets {
            self.point("targets spend_counter", address(&targets.spend_counter));
            self.point("targets cli_sso", address(&targets.cli_sso));
            self.point("targets config", address(&targets.config));
            self.point("targets auth", address(&targets.auth));
        }
        Box::pin(redis_answer(usage))
    }

    fn build_buffer_redis<'run>(
        &'run self,
        _usage_redis: Option<&'run Arc<RedisCache>>,
        _config: &'run Config,
        _secrets: &'run LiveSecrets,
        factory: &'run Arc<LiveClientFactory>,
    ) -> StepFuture<'run, Option<Arc<RedisCache>>> {
        self.point("build_buffer_redis factory", address(factory));
        self.redis_step("build_buffer_redis", self.buffer_redis)
    }

    fn jwt_auth<'run>(
        &'run self,
        cache: &'run Arc<GatewayAuthCache>,
        _config: &'run Config,
        agents: Arc<AgentRegistry>,
    ) -> BoxFuture<'run, Result<JwtHandler, StepError>> {
        self.point("jwt_registry", address(&agents));
        let memory = cache.memory_ttl;
        let redis = cache.redis_ttl;
        self.log
            .push(&format!("jwt_auth memory={memory:?} redis={redis:?}"));
        Box::pin(async { Ok(JwtHandler::default()) })
    }

    fn install_cli_model<'model>(
        &'model self,
        model: &'model CliModelConfig,
    ) -> BoxFuture<'model, Result<(), StepError>> {
        let model_name = &model.cli.user_model;
        let alias = &model.alias;
        let overrides = &model.cli.cli_overrides;
        let timeout = overrides.request_timeout;
        let max_tokens = overrides.max_tokens;
        let temperature = overrides.temperature;
        let headers = &overrides.headers;
        let drop_params = model.general.drop_params;
        let function_prompt = model.general.add_function_to_prompt;
        let budget = model.general.max_budget;
        self.log.push(&format!(
            "install_cli_model model={model_name:?} alias={alias:?} timeout={timeout:?} max_tokens={max_tokens:?} temperature={temperature:?} headers={headers:?} drop={drop_params} prompt={function_prompt} budget={budget:?}"
        ));
        Box::pin(async { Ok(()) })
    }

    fn prompt_injection<'run>(
        &'run self,
        _config: &'run Config,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.log_step(StartupStep::PromptInjection)
    }

    fn proxy_budget<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.log_step(StartupStep::ProxyBudget)
    }

    fn warm_spend<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
        _cache: &'run Arc<GatewayAuthCache>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.log_step(StartupStep::WarmSpend)
    }

    fn register_jobs(&self, inputs: BackgroundJobInputs) -> StepFuture<'_, RegisteredJobs> {
        let logged = self.log_step(StartupStep::BackgroundJobs);
        Box::pin(async move {
            logged.await?;
            *self.job_inputs.lock().unwrap() = Some(inputs);
            Ok(registered_jobs())
        })
    }

    fn default_team_budgets<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.log_step(StartupStep::DefaultTeamBudgets)
    }

    fn ui_settings<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _config: &'run Config,
    ) -> StepFuture<'run, SettingsStore> {
        let logged = self.log_step(StartupStep::UiSettings);
        Box::pin(async move {
            logged.await?;
            Ok(SettingsStore::from(Section::GeneralSettings))
        })
    }

    fn background_health_checks<'run>(
        &'run self,
        _database: Option<&'run DatabaseHandle>,
        _config: &'run Config,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.log_step(StartupStep::BackgroundHealthChecks)
    }

    fn adaptive_router_flusher(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.log_step(StartupStep::AdaptiveRouterFlusher)
    }

    fn model_info_refresh<'run>(
        &'run self,
        _request: ModelInfoRefreshRequest<'run>,
    ) -> StepFuture<'run, ModelInfoRefresh> {
        self.log.push("model_info_refresh");
        let answer = self.model_info;
        Box::pin(async move { Ok(model_info_answer(answer)) })
    }

    fn roi_scheduled_sync<'run>(
        &'run self,
        _scheduler: &'run AsyncMutex<ProxyScheduler>,
        roi: Arc<RoiSlot>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.point("roi_scheduled_sync roi", address(&roi));
        self.log_step(StartupStep::RoiScheduledSync)
    }

    fn start_tracing<'run>(
        &'run self,
        _config: &'run Config,
        _callbacks: &'run Arc<RwLock<CallbackRegistry>>,
    ) -> StepFuture<'run, Option<TraceStart>> {
        self.log.push("start_tracing");
        if self.tracing.is_yes() {
            let session: Box<dyn TracingSession> = Box::new(FakeTracing {
                log: self.log.clone(),
                closes: self.tracing_close,
            });
            let receiver = Arc::clone(&self.receiver);
            return Box::pin(async move { Ok(Some(TraceStart { receiver, session })) });
        }
        Box::pin(async { Ok(None) })
    }
}

pub(super) struct RecordingShutdown {
    pub(super) log: Log,
    pub(super) failure: Mutex<Option<ShutdownStep>>,
    pub(super) langfuse: Langfuse,
}

impl RecordingShutdown {
    fn trace_step<'run, F>(
        &'run self,
        step: ShutdownStep,
        operation: F,
    ) -> BoxFuture<'run, Result<(), StepError>>
    where
        F: Future<Output = ()> + Send + 'run,
    {
        self.log.push(&format!("step {step:?}"));
        let failed = *self.failure.lock().unwrap_or_else(PoisonError::into_inner) == Some(step);
        Box::pin(async move {
            operation.await;
            recorded_step(failed, "shutdown step")
        })
    }

    // the subscriber stops log a marker only when start handed them no sync
    fn subscriber_step(
        &self,
        step: ShutdownStep,
        deployment_sync: Option<&Arc<DeploymentSync>>,
    ) -> BoxFuture<'_, Result<(), StepError>> {
        if deployment_sync.is_none() {
            self.log.push(WITHOUT_DEPLOYMENT_SYNC);
        }
        self.trace_step(step, async {})
    }
}

impl ShutdownSteps for RecordingShutdown {
    fn remove_info_job<'run>(
        &'run self,
        _job: &'run mut ModelInfoRefresh,
        _scheduler: Option<&'run AsyncMutex<ProxyScheduler>>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::RemoveModelInfoJob, async {})
    }

    fn pause_scheduled_jobs<'run>(
        &'run self,
        _scheduler: Option<&'run AsyncMutex<ProxyScheduler>>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::PauseScheduledJobs, async {})
    }

    fn start_shutdown<'run>(
        &'run self,
        _state: &'run ShutdownState,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::StartShutdown, async {})
    }

    fn wait_for_drain<'run>(
        &'run self,
        _state: &'run ShutdownState,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::WaitForDrain, async {})
    }

    fn stop_audit<'run>(&'run self, audit: &'run AuditService) -> StepUnit<'run> {
        self.trace_step(ShutdownStep::StopAudit, async move {
            let _report = audit.shutdown().await;
        })
    }

    fn stop_token_refresh<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run> {
        self.trace_step(ShutdownStep::StopTokenRefresh, running.stop_refresh())
    }

    fn stop_health_watchdog<'run>(
        &'run self,
        lifecycle: &'run DatabaseLifecycle,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.log.push("step StopHealthWatchdog");
        let failed = *self.failure.lock().unwrap_or_else(PoisonError::into_inner)
            == Some(ShutdownStep::StopHealthWatchdog);
        Box::pin(async move {
            lifecycle.stop().await;
            recorded_step(failed, "shutdown step")
        })
    }

    fn stop_view_setup(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.trace_step(ShutdownStep::StopViewSetup, async {})
    }

    fn drain_spend_producer<'run>(
        &'run self,
        _producer: Option<&'run SpendProducerHandle>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::DrainSpendProducer, async {})
    }

    fn stop_in_flight_jobs<'run>(
        &'run self,
        _scheduler: Option<&'run AsyncMutex<ProxyScheduler>>,
        _environment: &'run BTreeMap<String, String>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::StopInFlightJobs, async {})
    }

    fn flush_spend_counters<'run>(
        &'run self,
        _runtime: Option<&'run Arc<SpendRuntime>>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::FlushSpendCounters, async {})
    }

    fn drain_spend_logs<'run>(
        &'run self,
        _runtime: Option<&'run Arc<SpendRuntime>>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::DrainSpendLogs, async {})
    }

    fn stop_config_sync<'run>(
        &'run self,
        sync: Option<&'run Arc<DeploymentSync>>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.subscriber_step(ShutdownStep::StopConfigSync, sync)
    }

    fn stop_auth_invalidation<'run>(
        &'run self,
        sync: Option<&'run Arc<DeploymentSync>>,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.subscriber_step(ShutdownStep::StopAuthInvalidation, sync)
    }

    fn join_config_workers<'run>(&'run self, workers: &'run Workers) -> StepUnit<'run> {
        self.trace_step(ShutdownStep::JoinConfigWorkers, async move {
            let _joined = workers.shutdown().await;
        })
    }

    fn deregister_heartbeat<'run>(
        &'run self,
        heartbeat: &'run dyn WorkerHeartbeat,
    ) -> StepUnit<'run> {
        self.trace_step(ShutdownStep::DeregisterHeartbeat, heartbeat.deregister())
    }

    fn flush_gateway_requests<'run>(
        &'run self,
        _database: &'run DatabaseHandle,
        _accumulator: &'run GatewayRequestAccumulator,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::FlushGatewayRequests, async {})
    }

    fn disconnect_database<'run>(&'run self, running: &'run mut Running) -> StepUnit<'run> {
        self.trace_step(ShutdownStep::DisconnectDatabase, running.close())
    }

    fn drain_post_call_redis_batches(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.trace_step(ShutdownStep::DrainPostCallRedisBatches, async {})
    }

    fn disconnect_response_cache<'run>(
        &'run self,
        _tracker: &'run CacheWriteTracker,
        _runtime: &'run CacheRuntime,
    ) -> BoxFuture<'run, Result<(), StepError>> {
        self.trace_step(ShutdownStep::DisconnectResponseCache, async {})
    }

    fn close_jwt_handler(&self, _handler: &JwtHandler) -> BoxFuture<'_, Result<(), StepError>> {
        self.trace_step(ShutdownStep::CloseJwtHandler, async {})
    }

    fn close_writer_client(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.trace_step(ShutdownStep::CloseWriterClient, async {})
    }

    fn billing_metrics_shutdown(
        &self,
        _registry: Option<&Arc<ActiveRecorderRegistry>>,
    ) -> BoxFuture<'_, Result<(), StepError>> {
        self.trace_step(ShutdownStep::BillingMetricsShutdown, async {})
    }

    fn flush_langfuse(&self) -> BoxFuture<'_, Result<Option<bool>, StepError>> {
        self.log.push("flush_langfuse");
        let outcome = self.langfuse;
        Box::pin(async move {
            match outcome {
                Langfuse::Absent => Ok(None),
                Langfuse::Flushed => Ok(Some(true)),
                Langfuse::Incomplete => Ok(Some(false)),
                Langfuse::Failed => Err(StepError::new(
                    "langfuse",
                    io::Error::other("export channel closed"),
                )),
            }
        })
    }
}
