use std::sync::Arc;

use betterlite_config::collector::load_spend_traceback_policy;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::{LockError, SystemJitter};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_commit::daily::postgres::PostgresDailyChunks;
use betterlite_db::spend_flush::daily::DailyCommitParts;
use betterlite_db::spend_flush::redis::jobs::SPEND_JOB_RETRIES;
use betterlite_db::spend_log_storage::postgres::PostgresSpendLogsWriter;
use betterlite_db::tool_spend::TokioPause;
use betterlite_db::window_spend::sql::SqlWindowSpendLogs;
use betterlite_db::window_spend::store::WindowSpendStore;
use betterlite_env::EnvError;
use betterlite_logging::logging_service_events::pod_lock::PipelineSlot;
use betterlite_server::spend::runtime::canceller::statement_canceller;
use betterlite_server::spend::runtime::failures::SpendErrorLog;
use betterlite_server::spend::runtime::parts::{SpendFlushParts, SpendRuntimeParts};
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeError, SpendRuntimeSettings};
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server::state::cost_service::{CostInputs, SlotError, build_cost_service};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use super::Runner;
use super::redis::{RedisSelection, Selecting};
use crate::db_config_overlay::tracebacks::TRACEBACKS_VARIABLE;
use crate::deployment_sync::ports::DatabaseHandle;

mod tests;

#[derive(Debug, thiserror::Error)]
pub(super) enum SpendInstallError {
    #[error(transparent)]
    Runtime(#[from] Box<SpendRuntimeError>),
    #[error("the spend pricing could not be built")]
    Pricing(#[from] Box<SlotError>),
    #[error("the spend commit jitter could not be seeded")]
    Jitter(#[from] LockError),
    #[error("LITELLM_SUPPRESS_SPEND_LOG_TRACEBACKS could not be read")]
    Tracebacks(#[from] EnvError),
}

// what the install reads: start's runner, the Redis selection's inputs and what it selected
pub(super) struct SpendInstall<'run> {
    pub(super) runner: &'run Runner<'run>,
    pub(super) selecting: &'run Selecting<'run>,
    pub(super) redis: &'run RedisSelection,
    // the stored litellm_settings the cost adjustments read, the one store the server's cost service reads too
    pub(super) overrides: &'run Arc<RuntimeOverrides>,
}

// DBSpendUpdateWriter's one set of queues at update_values' position; with a database the flush parts every commit reads
pub(super) async fn install_spend_runtime(
    inputs: &SpendInstall<'_>,
) -> Result<(), SpendInstallError> {
    let runner = inputs.runner;
    let (config, environment) = (&runner.inputs.config, &runner.inputs.environment);
    let settings = SpendRuntimeSettings::from_policy(&config.sections.spend_storage, environment)
        .map_err(Box::new)?;
    let selecting = inputs.selecting;
    // the live map, so a value the overlay already wrote at startup is the one every spend reader starts from
    let live = selecting.shared.environment.lock().await;
    let stored = live.get(TRACEBACKS_VARIABLE).cloned();
    drop(live);
    let policy = load_spend_traceback_policy(stored.as_deref())?;
    selecting.tracebacks.send_replace(policy);
    let runtime = SpendRuntime::new(settings, runtime_parts(inputs)?).map_err(Box::new)?;
    selecting
        .first
        .spend_runtime
        .set(Arc::clone(&runtime))
        .map_err(|_installed| Box::new(SpendRuntimeError::AlreadyInstalled))?;
    if let Some(handle) = selecting.database {
        runtime
            .attach_flush(flush_parts(inputs, handle)?)
            .map_err(Box::new)?;
    }
    Ok(())
}

fn runtime_parts(inputs: &SpendInstall<'_>) -> Result<SpendRuntimeParts, SpendInstallError> {
    let runner = inputs.runner;
    let (config, environment) = (&runner.inputs.config, &runner.inputs.environment);
    let chat = inputs.selecting.chat;
    let model_cost = chat.model_cost.load();
    let cost_inputs = CostInputs {
        environment,
        bundled_catalog: &model_cost.catalog,
        http: &chat.client,
        overrides: inputs.overrides,
    };
    let pricing = build_cost_service(config, cost_inputs, runner.inputs.startup.timezones())
        .map_err(Box::new)?;
    let tracebacks = inputs.selecting.tracebacks.subscribe();
    let leases = &inputs.redis.leases;
    // the server's logging wiring fills the leases' pipeline slot, so the queue and buffer events wait on the same one
    let events = Arc::new(PipelineSlot {
        pipeline: Arc::clone(&leases.events),
    });
    Ok(SpendRuntimeParts {
        spend_logs: inputs.selecting.database.map(|handle| {
            Arc::new(PostgresSpendLogsWriter {
                store: PostgresStore::clone(&handle.store),
            })
        }),
        redis: inputs.redis.buffer.as_ref().map(Arc::clone),
        pricing: Arc::new(pricing),
        leases: Arc::clone(&leases.manager),
        failures: Arc::new(SpendErrorLog {
            tracebacks: tracebacks.clone(),
        }),
        queue_events: Arc::<PipelineSlot>::clone(&events),
        redis_events: events,
        tracebacks,
    })
}

// one SpendFlushParts over the opened store, the gateway key cache, start's spend counters and its failure alerts
fn flush_parts(
    inputs: &SpendInstall<'_>,
    handle: &DatabaseHandle,
) -> Result<Arc<SpendFlushParts>, SpendInstallError> {
    let (runner, selecting) = (inputs.runner, inputs.selecting);
    let first = selecting.first;
    let canceller = statement_canceller(
        &runner.inputs.config,
        &runner.inputs.environment,
        &selecting.shared.secrets,
    );
    let store = &handle.store;
    Ok(Arc::new(SpendFlushParts {
        store: Arc::clone(store),
        user_api_keys: Arc::clone(&selecting.shared.auth_cache.cache),
        spend_counters: Arc::clone(&first.spend_counter_cache),
        daily: Arc::new(DailyCommitParts {
            writer: Arc::new(PostgresDailyChunks {
                store: PostgresStore::clone(store),
            }),
            retries: SPEND_JOB_RETRIES,
            clock: Arc::new(SystemWriteClock),
            jitter: Arc::new(SystemJitter::try_new()?),
            pause: Arc::new(TokioPause),
            failures: Arc::<DbFailureAlerts>::clone(&first.failure_alerts),
        }),
        canceller: Arc::from(canceller),
        window_store: WindowSpendStore::from_store(PostgresStore::clone(store)),
        window_logs: SqlWindowSpendLogs {
            store: PostgresStore::clone(store),
        },
    }))
}
