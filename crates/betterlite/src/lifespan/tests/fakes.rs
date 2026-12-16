use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::types::Config;
use betterlite_db::db_lifecycle::HealthFailureReporter;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server::spend::runtime::SpendRuntime;
use betterlite_server::spend::startup::SpendProducerHandle;
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::database_startup::native::Running;
use rust_decimal::Decimal;

use crate::background_jobs::{BackgroundJobInputs, ModelInfoRefresh, RegisteredJobs};
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::{BoxFuture, ProxyScheduler};
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::initialize::CliModelConfig;
use crate::startup_checks::database_steps::OpenDatabase;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;
use crate::verbose_levels::LevelPlan;

use super::super::ports::{
    AgentGrantMigration, ShutdownStep, ShutdownSteps, StartupStep, StartupSteps, StepError,
    TracingSession,
};
use super::support::{self, FixtureGuard};
use super::{Answer, GrantAnswer, Langfuse, Log};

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

struct FakeTracing {
    log: Log,
    closes: Answer,
}

impl TracingSession for FakeTracing {
    fn close(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.log.push("tracing_close");
        Box::pin(async move { self.closes.require("tracing close", "client stopped") })
    }
}

pub(super) struct RecordingStartup {
    pub(super) log: Log,
    pub(super) database: Answer,
    pub(super) model_info: Answer,
    pub(super) usage_redis: Answer,
    pub(super) buffer_redis: Answer,
    pub(super) tracing: Answer,
    pub(super) tracing_close: Answer,
    pub(super) budget: Decimal,
    pub(super) buffer_flag: Option<BoolOrText>,
    pub(super) steps_that_fail: Mutex<Vec<StartupStep>>,
    pub(super) password_error: Mutex<Option<&'static str>>,
    pub(super) grants: Mutex<VecDeque<GrantAnswer>>,
    guards: Mutex<Vec<FixtureGuard>>,
}

impl RecordingStartup {
    pub(super) fn new(log: &Log) -> Self {
        Self {
            log: log.clone(),
            database: Answer::No,
            model_info: Answer::No,
            usage_redis: Answer::No,
            buffer_redis: Answer::No,
            tracing: Answer::No,
            tracing_close: Answer::Yes,
            budget: Decimal::ZERO,
            buffer_flag: None,
            steps_that_fail: Mutex::new(Vec::new()),
            password_error: Mutex::new(None),
            grants: Mutex::new(VecDeque::new()),
            guards: Mutex::new(Vec::new()),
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
}

impl StartupSteps for RecordingStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        let package = plan.package;
        self.log.push(&format!("apply_verbose_levels {package:?}"));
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

    fn database_setup<'a>(
        &'a self,
        config: &'a Config,
        environment: &'a BTreeMap<String, String>,
        _lookup: &'a SecretLookup,
        reporter: Arc<dyn HealthFailureReporter>,
    ) -> BoxFuture<'a, Result<Option<OpenDatabase>, StepError>> {
        self.log.push("database_setup");
        let database = self.database;
        Box::pin(async move {
            if !database.is_yes() {
                return Ok(None);
            }
            let opened = support::open_database(config, environment, reporter).await?;
            self.guards
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(opened.guard);
            Ok(Some(opened.database))
        })
    }

    fn migrations<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
        _config: &'a Config,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log_step(StartupStep::Migrations)
    }

    fn password_migration<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
    ) -> BoxFuture<'a, Result<String, StepError>> {
        self.log.push("password_migration");
        let failure = *self
            .password_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Box::pin(async move { password_result(failure) })
    }

    fn agent_grant_migration<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
        _agents: Arc<AgentRegistry>,
    ) -> BoxFuture<'a, Result<AgentGrantMigration, StepError>> {
        self.log.push("agent_grant_migration");
        let answer = self
            .grants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        Box::pin(async move {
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
        })
    }

    fn select_usage_redis<'a>(
        &'a self,
        _database: Option<&'a DatabaseHandle>,
        _config: &'a Config,
        _environment: &'a BTreeMap<String, String>,
        _lookup: &'a SecretLookup,
    ) -> BoxFuture<'a, Result<Option<Arc<RedisCache>>, StepError>> {
        self.log.push("select_usage_redis");
        let usage = self.usage_redis;
        Box::pin(async move {
            if usage.is_yes() {
                return Ok(Some(Arc::new(support::dead_redis().await)));
            }
            Ok(None)
        })
    }

    fn build_buffer_redis<'a>(
        &'a self,
        _usage_redis: Option<&'a Arc<RedisCache>>,
        _config: &'a Config,
        _environment: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<Option<Arc<RedisCache>>, StepError>> {
        self.log.push("build_buffer_redis");
        let buffer = self.buffer_redis;
        Box::pin(async move {
            if buffer.is_yes() {
                return Ok(Some(Arc::new(support::dead_redis().await)));
            }
            Ok(None)
        })
    }

    fn jwt_auth<'a>(
        &'a self,
        cache: &'a Arc<GatewayAuthCache>,
        _config: &'a Config,
        _agents: Arc<AgentRegistry>,
    ) -> BoxFuture<'a, Result<JwtHandler, StepError>> {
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
        let model_name = &model.model;
        let alias = &model.params.alias;
        let timeout = model.params.request_timeout;
        let max_tokens = model.params.max_tokens;
        let temperature = model.params.temperature;
        let headers = &model.params.headers;
        let drop_params = model.general.drop_params;
        let function_prompt = model.general.add_function_to_prompt;
        let budget = model.general.max_budget;
        self.log.push(&format!(
            "install_cli_model model={model_name:?} alias={alias:?} timeout={timeout:?} max_tokens={max_tokens:?} temperature={temperature:?} headers={headers:?} drop={drop_params} prompt={function_prompt} budget={budget:?}"
        ));
        Box::pin(async { Ok(()) })
    }

    fn prompt_injection<'a>(&'a self, _config: &'a Config) -> BoxFuture<'a, Result<(), StepError>> {
        self.log_step(StartupStep::PromptInjection)
    }

    fn proxy_budget<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
        _config: &'a Config,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log_step(StartupStep::ProxyBudget)
    }

    fn warm_spend<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
        _config: &'a Config,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log_step(StartupStep::WarmSpend)
    }

    fn register_jobs(
        &self,
        _inputs: BackgroundJobInputs,
    ) -> BoxFuture<'_, Result<RegisteredJobs, StepError>> {
        Box::pin(async {
            Err(StepError::new(
                "register_jobs",
                io::Error::other("background job inputs are not built yet"),
            ))
        })
    }

    fn default_team_budgets<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
        _config: &'a Config,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log_step(StartupStep::DefaultTeamBudgets)
    }

    fn ui_settings<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
        _config: &'a Config,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log_step(StartupStep::UiSettings)
    }

    fn background_health_checks<'a>(
        &'a self,
        _database: Option<&'a DatabaseHandle>,
        _config: &'a Config,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log_step(StartupStep::BackgroundHealthChecks)
    }

    fn adaptive_router_flusher(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.log_step(StartupStep::AdaptiveRouterFlusher)
    }

    fn model_info_refresh<'a>(
        &'a self,
        _config: &'a Config,
        _environment: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<ModelInfoRefresh, StepError>> {
        self.log.push("model_info_refresh");
        let model_info = self.model_info;
        Box::pin(async move {
            if model_info.is_yes() {
                return Ok(ModelInfoRefresh::Proxy);
            }
            Ok(ModelInfoRefresh::Disabled)
        })
    }

    fn roi_scheduled_sync<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
        _config: &'a Config,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log_step(StartupStep::RoiScheduledSync)
    }

    fn start_tracing(&self) -> BoxFuture<'_, Result<Option<Box<dyn TracingSession>>, StepError>> {
        self.log.push("start_tracing");
        if self.tracing.is_yes() {
            let session: Box<dyn TracingSession> = Box::new(FakeTracing {
                log: self.log.clone(),
                closes: self.tracing_close,
            });
            return Box::pin(async move { Ok(Some(session)) });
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
    fn record<'a>(&'a self, step: ShutdownStep) -> BoxFuture<'a, Result<(), StepError>> {
        self.log.push(&format!("step {step:?}"));
        let failed = *self.failure.lock().unwrap_or_else(PoisonError::into_inner) == Some(step);
        Box::pin(async move { recorded_step(failed, "shutdown step") })
    }
}

impl ShutdownSteps for RecordingShutdown {
    fn remove_model_info_job<'a>(
        &'a self,
        _job: &'a mut ModelInfoRefresh,
        _scheduler: Option<&'a mut ProxyScheduler>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::RemoveModelInfoJob)
    }

    fn pause_scheduled_jobs<'a>(
        &'a self,
        _scheduler: Option<&'a mut ProxyScheduler>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::PauseScheduledJobs)
    }

    fn start_shutdown<'a>(
        &'a self,
        _state: &'a ShutdownState,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::StartShutdown)
    }

    fn wait_for_drain<'a>(
        &'a self,
        _state: &'a ShutdownState,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::WaitForDrain)
    }

    fn stop_token_refresh<'a>(
        &'a self,
        running: &'a mut Running,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log.push("step StopTokenRefresh");
        let failed = *self.failure.lock().unwrap_or_else(PoisonError::into_inner)
            == Some(ShutdownStep::StopTokenRefresh);
        Box::pin(async move {
            running.stop_refresh().await;
            recorded_step(failed, "shutdown step")
        })
    }

    fn stop_health_watchdog<'a>(
        &'a self,
        lifecycle: &'a DatabaseLifecycle,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log.push("step StopHealthWatchdog");
        let failed = *self.failure.lock().unwrap_or_else(PoisonError::into_inner)
            == Some(ShutdownStep::StopHealthWatchdog);
        Box::pin(async move {
            lifecycle.stop().await;
            recorded_step(failed, "shutdown step")
        })
    }

    fn stop_view_setup(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.record(ShutdownStep::StopViewSetup)
    }

    fn drain_spend_producer<'a>(
        &'a self,
        _producer: Option<&'a SpendProducerHandle>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::DrainSpendProducer)
    }

    fn stop_in_flight_jobs<'a>(
        &'a self,
        _scheduler: Option<&'a mut ProxyScheduler>,
        _environment: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::StopInFlightJobs)
    }

    fn flush_spend_counters<'a>(
        &'a self,
        _runtime: Option<&'a Arc<SpendRuntime>>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::FlushSpendCounters)
    }

    fn drain_spend_logs<'a>(
        &'a self,
        _runtime: Option<&'a Arc<SpendRuntime>>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::DrainSpendLogs)
    }

    fn stop_config_sync<'a>(
        &'a self,
        _deployment_sync: Option<&'a Arc<DeploymentSync>>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::StopConfigSync)
    }

    fn stop_auth_invalidation<'a>(
        &'a self,
        _deployment_sync: Option<&'a Arc<DeploymentSync>>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::StopAuthInvalidation)
    }

    fn deregister_heartbeat<'a>(
        &'a self,
        running: &'a mut Running,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log.push("step DeregisterHeartbeat");
        let failed = *self.failure.lock().unwrap_or_else(PoisonError::into_inner)
            == Some(ShutdownStep::DeregisterHeartbeat);
        Box::pin(async move {
            running.stop_heartbeat().await;
            recorded_step(failed, "shutdown step")
        })
    }

    fn flush_gateway_requests<'a>(
        &'a self,
        _database: &'a DatabaseHandle,
        _accumulator: &'a GatewayRequestAccumulator,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::FlushGatewayRequests)
    }

    fn disconnect_database<'a>(
        &'a self,
        running: &'a mut Running,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.log.push("step DisconnectDatabase");
        let failed = *self.failure.lock().unwrap_or_else(PoisonError::into_inner)
            == Some(ShutdownStep::DisconnectDatabase);
        Box::pin(async move {
            running.close().await;
            recorded_step(failed, "shutdown step")
        })
    }

    fn drain_post_call_redis_batches(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.record(ShutdownStep::DrainPostCallRedisBatches)
    }

    fn disconnect_response_cache<'a>(
        &'a self,
        _tracker: &'a CacheWriteTracker,
        _runtime: Option<&'a Arc<CacheRuntime>>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        self.record(ShutdownStep::DisconnectResponseCache)
    }

    fn close_jwt_handler(&self, _handler: &JwtHandler) -> BoxFuture<'_, Result<(), StepError>> {
        self.record(ShutdownStep::CloseJwtHandler)
    }

    fn close_writer_client(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.record(ShutdownStep::CloseWriterClient)
    }

    fn billing_metrics_shutdown(
        &self,
        _registry: Option<&Arc<ActiveRecorderRegistry>>,
    ) -> BoxFuture<'_, Result<(), StepError>> {
        self.record(ShutdownStep::BillingMetricsShutdown)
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
