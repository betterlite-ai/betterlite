use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_failures::metrics::SystemWallClock;
use betterlite_db::gateway_request_tracking::gateway_request_redis::GatewayRequestRedisBuffer;
use betterlite_db::gateway_request_tracking::gateway_request_redis::adapters::{
    PodLockLease, RedisGatewayRequestsList,
};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::worker_heartbeat::SystemWorkerIdentity;
use betterlite_logging::finops::metering::clock::SystemClock as MeteringClock;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::spend::capture_rate::CaptureRateAlert;
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_guardrails::failure_hook::alerts::AlertError;
use betterlite_server_management::jobs::ptu::attribution::EnvironmentAttribution;
use betterlite_server_management::jobs::ptu::task::{PtuRollupInputs, ScheduledPtuRollup};
use betterlite_server_spend::finops::cloudzero_routes::transport::{
    ProxiedBillingTransport, SystemClock as CloudZeroClock,
};
use tokio::sync::Mutex as AsyncMutex;

use super::{JobSources, STEP};
use crate::background_jobs::adapters::capture_rate::{CaptureRate, CaptureRateParts};
use crate::background_jobs::adapters::prometheus_jobs::{PrometheusLoggers, prometheus_budget};
use crate::background_jobs::adapters::ptu_rollup::{PtuRollup, RouterDeployments};
use crate::background_jobs::bodies::finops::engines::{EngineParts, FocusEngines, MavvrikEngines};
use crate::background_jobs::bodies::finops::{CallbackNames, FinopsExports};
use crate::background_jobs::heartbeat::PostgresHeartbeat;
use crate::background_jobs::inputs::{
    BackgroundJobHandles, CurrentGeneralSettings, PrometheusBudget,
};
use crate::background_jobs::ports::{GatewayFlush, SpendExports};
use crate::db_config_overlay::state::OverlayState;
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::{BoxFuture, SystemClock as JobClock};
use crate::lifespan::error::StepError;
use crate::lifespan::production::gateway_requests::{
    BoundedGatewayRequests, GATEWAY_FLUSH_DEADLINE, gateway_flush,
};
use crate::lifespan::startup::Runner;
use crate::lifespan::sync_wiring::jobs::JobParts;

// what the registration takes beside the bodies: one lock, one heartbeat, the Prometheus loggers and the export ports
pub(super) fn job_parts(
    runner: &Runner<'_>,
    sources: JobSources<'_>,
    handles: BackgroundJobHandles,
    current: CurrentGeneralSettings,
) -> Result<JobParts, StepError> {
    let (first, shared) = (sources.first, &sources.assembled.shared);
    let logging = &shared.proxy_logging;
    let loggers = Arc::new(PrometheusLoggers {
        callbacks: Arc::clone(&shared.callbacks),
    });
    // the scheduler's job is the process's one ProxyWorkerHeartbeat, deregistered at stop
    let heartbeat = PostgresHeartbeat::new(sources.database.clone(), None, &SystemWorkerIdentity)
        .map_err(|error| StepError::new(STEP, error))?;
    Ok(JobParts {
        additional_caches: vec![Arc::clone(&first.spend_counter_cache.in_memory_cache)],
        byok_credentials: Arc::clone(&sources.assembled.mcp.byok_credentials),
        logging: Arc::clone(logging),
        // slack_alerting_instance.alerting is not None
        slack_alerting: logging
            .alerting()
            .map(|_destinations| logging.alerting_args()),
        tasks: first.tasks.clone(),
        clock: Arc::new(JobClock),
        defaults: JobDefaults::from_env(&runner.inputs.environment)
            .map_err(|error| StepError::new(STEP, error))?,
        spend_lock: Arc::<PodLockManager<RedisLockCache>>::clone(
            &sources.model_sync.spend_leases.manager,
        ),
        current_general_settings: current,
        gateway_flush: job_gateway_flush(sources)?,
        gateway_requests: Arc::clone(&shared.gateway_requests),
        handles,
        heartbeat: Arc::new(heartbeat),
        prometheus_budget: budget_metrics(runner, sources, Arc::clone(&loggers)),
        ptu_rollup: Arc::new(PtuRollup::new(Arc::new(ptu_rollup(runner, sources)))),
        spend_capture_rate: Arc::new(capture_rate(sources, loggers)),
        spend_exports: spend_exports(runner, sources),
    })
}

// update_gateway_requests_job's flush: the stop step's bounded upsert, with _gateway_request_redis_buffer resolved once
fn job_gateway_flush(sources: JobSources<'_>) -> Result<GatewayFlush, StepError> {
    let database = BoundedGatewayRequests {
        store: Arc::clone(&sources.database.store),
        deadline: GATEWAY_FLUSH_DEADLINE,
    };
    let installed = sources.first.spend_runtime.get();
    let settings = installed.map(|runtime| &runtime.settings);
    // the transaction buffer Redis and the writer's pod lock, only with use_redis_transaction_buffer on
    let enabled = settings.filter(|policy| policy.use_redis_transaction_buffer);
    let (Some(policy), Some(cache)) = (enabled, sources.redis.buffer.as_ref()) else {
        return Ok(gateway_flush(database, None));
    };
    let dequeue_count =
        usize::try_from(policy.dequeue_count).map_err(|error| StepError::new(STEP, error))?;
    let buffer = GatewayRequestRedisBuffer {
        list: Arc::new(RedisGatewayRequestsList {
            cache: Arc::clone(cache),
        }),
        lease: Arc::new(PodLockLease {
            manager: Arc::clone(&sources.model_sync.spend_leases.manager),
        }),
        dequeue_count,
    };
    Ok(gateway_flush(database, Some(buffer)))
}

// initialize_budget_metrics_cron_job over the store, the writer's pod lock and max_end_user_budget_id
fn budget_metrics(
    runner: &Runner<'_>,
    sources: JobSources<'_>,
    loggers: Arc<PrometheusLoggers>,
) -> PrometheusBudget {
    let sections = &runner.inputs.config.sections;
    prometheus_budget(
        sections.prometheus_budget_refresh,
        loggers,
        Arc::clone(&sources.database.store),
        Arc::clone(&sources.model_sync.spend_leases.manager),
        sections.end_user_registry.max_end_user_budget_id.clone(),
    )
}

// _scheduled_ptu_rollup over the installed router, the writer's pod lock and the database failure alerts
fn ptu_rollup(
    runner: &Runner<'_>,
    sources: JobSources<'_>,
) -> ScheduledPtuRollup<RedisLockCache, DbFailureAlerts> {
    let shared = &sources.assembled.shared;
    ScheduledPtuRollup {
        inputs: PtuRollupInputs {
            store: PostgresStore::clone(&sources.database.store),
            deployments: Arc::new(RouterDeployments {
                router: Arc::clone(&shared.router),
            }),
            lock: Arc::clone(&sources.model_sync.spend_leases.manager),
            alerts: Some(Arc::clone(&sources.first.failure_alerts)),
            attribution: Arc::new(EnvironmentAttribution {
                configured: runner.inputs.config.environment_variables.clone(),
                secrets: Arc::clone(&shared.secrets),
            }),
            clock: Arc::new(SystemWallClock),
        },
    }
}

// spend_capture_rate_check_job's port: the billing reads go through the chat executor's client
fn capture_rate(
    sources: JobSources<'_>,
    loggers: Arc<PrometheusLoggers>,
) -> CaptureRate<AlertError> {
    let (assembled, first) = (sources.assembled, sources.first);
    let alert: Arc<dyn CaptureRateAlert<Error = AlertError>> =
        Arc::<DbFailureAlerts>::clone(&first.failure_alerts);
    CaptureRate::new(CaptureRateParts {
        store: Arc::clone(&sources.database.store),
        secrets: SecretLookup::clone(&assembled.shared.secrets),
        environment: Arc::clone(&assembled.shared.environment),
        workers: Arc::clone(&assembled.loaded.values.workers),
        http_get: Arc::new(assembled.chat.client.clone()),
        publisher: loggers,
        alert,
        clock: Arc::new(JobClock),
    })
}

// B10385's FinOps exports over the handle, the cipher, the Vantage loggers and the live litellm.callbacks names
fn spend_exports(runner: &Runner<'_>, sources: JobSources<'_>) -> Arc<dyn SpendExports> {
    let assembled = sources.assembled;
    let environment = runner.inputs.environment.clone();
    let engines = FocusEngines {
        parts: EngineParts {
            environment: Arc::new(environment.clone()),
            client: Arc::new(assembled.chat.client.clone()),
            aws: Arc::clone(&assembled.aws),
            store: Arc::clone(&sources.database.store),
        },
    };
    let leases = &sources.model_sync.spend_leases.manager;
    Arc::new(FinopsExports {
        database: sources.database.clone(),
        cipher: Arc::clone(&assembled.loaded.values.cipher),
        vantage_loggers: Arc::clone(&assembled.shared.vantage_loggers),
        names: callback_names(Arc::clone(&assembled.config_sync.overlay)),
        cloudzero_loggers: Mutex::new(Vec::new()),
        focus_loggers: Mutex::new(Vec::new()),
        mavvrik_loggers: Vec::new(),
        focus_factory: engines.clone(),
        mavvrik_factory: MavvrikEngines::from(engines),
        environment,
        clock: Arc::new(MeteringClock),
        pod_lock: Some(Arc::<PodLockManager<RedisLockCache>>::clone(leases)),
        tasks: sources.first.tasks.clone(),
        cloudzero_transport: ProxiedBillingTransport {
            client: Arc::new(assembled.chat.client.clone()),
        },
        cloudzero_clock: CloudZeroClock,
        timezone_database: runner.inputs.startup.timezones(),
        lease: Some(Arc::<PodLockManager<RedisLockCache>>::clone(leases)),
    })
}

// litellm.callbacks as the live litellm_settings hold it, read on each export check
fn callback_names(overlay: Arc<AsyncMutex<OverlayState>>) -> CallbackNames {
    Arc::new(move || -> BoxFuture<'static, Vec<String>> {
        let state = Arc::clone(&overlay);
        Box::pin(async move {
            let live = state.lock().await.live_config();
            live.lock()
                .await
                .litellm_settings
                .get("callbacks")
                .and_then(JsonValue::as_array)
                .map_or_else(Vec::new, |entries| {
                    entries
                        .iter()
                        .filter_map(JsonValue::as_str)
                        .map(str::to_owned)
                        .collect()
                })
        })
    })
}
