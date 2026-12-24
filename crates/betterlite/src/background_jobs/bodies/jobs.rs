use std::future::Future;
use std::sync::Arc;

use betterlite_db::budget_sweep::{BudgetSweep, settings::BudgetResetSettings};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::spend_flush::redis::jobs::{DailyTagSpendFlush, SpendUpdateJob};
use betterlite_db::spend_flush::redis::leader::dispatch::SpendUpdateTransactionHandler;
use betterlite_server::spend::runtime::SpendRuntimeSlot;
use tokio_util::task::TaskTracker;

use super::super::inputs::LockedJobFactory;
use super::super::ports::StartTask;
use super::adapters::{FlushPassAdapter, LogsAdapter, PhasesAdapter, TagAdapter};
use super::inputs::JobBodyInputs;
use super::locks::{SharedLockCache, shared_budget_manager};
use super::ports::{ResetPhasePort, SpendFlushPassPort, SpendLogsPort};
use crate::job_scheduler::{BoxFuture, JobFn};

pub(super) mod fallback_stats;
pub(super) mod key_rotation;
pub(super) mod periodic_reload;
pub mod spend_cleanup;
pub(super) mod ui_session_cleanup;

pub(super) fn deps_job<D, F, Fut>(deps: Arc<D>, run: F) -> JobFn
where
    D: Send + Sync + 'static,
    F: Fn(Arc<D>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    Arc::new(move || -> BoxFuture<'static, ()> {
        let state = Arc::clone(&deps);
        Box::pin(run(state))
    })
}

pub(super) fn spend_handles(inputs: &JobBodyInputs) -> (JobFn, JobFn, Option<StartTask>) {
    let logs = Arc::clone(&inputs.spend_flush.logs);
    let update_spend = spend_update_job(
        Arc::clone(&inputs.spend_flush.redis_pass),
        Arc::clone(&inputs.spend_flush.memory_pass),
        Arc::clone(&logs),
        Arc::clone(&inputs.spend_runtime),
    );
    let tag_slot = Arc::clone(&inputs.spend_runtime);
    let update_daily_tag_spend = flush_job(
        Arc::clone(&inputs.spend_flush.redis_tags),
        Arc::clone(&inputs.spend_flush.memory_tags),
        move |redis_port, memory_port| {
            let use_redis = tag_slot
                .get()
                .is_some_and(|runtime| runtime.settings.use_redis_transaction_buffer);
            let redis = TagAdapter(redis_port);
            let memory = TagAdapter(memory_port);
            async move {
                let flush = DailyTagSpendFlush::select(use_redis, &redis, &memory);
                if let Err(error) = flush.update_daily_tag_spend().await {
                    tracing::error!(%error, "the daily tag spend update failed");
                }
            }
        },
    );
    (
        update_spend,
        update_daily_tag_spend,
        Some(monitor_start(&inputs.spend_runtime, logs)),
    )
}

// register_on starts the monitor after start may have installed the runtime, so the slot is read then
fn monitor_start(slot: &SpendRuntimeSlot, logs: Arc<dyn SpendLogsPort>) -> StartTask {
    let installed = Arc::clone(slot);
    let service = Arc::new(LogsAdapter(logs));
    Arc::new(move || {
        let Some(runtime) = installed.get() else {
            tracing::debug!(
                "no spend runtime is installed, so the spend log size monitor stays off"
            );
            return;
        };
        if runtime.settings.writer.disable_spend_logs != Some(false) {
            return;
        }
        if let Err(error) = runtime.monitor.start(
            Arc::clone(&service),
            Arc::clone(&runtime.logs),
            runtime.settings.monitor,
        ) {
            tracing::warn!(%error, "the spend log size monitor did not start");
        }
    })
}

fn flush_job<R, M, F, Fut>(redis: Arc<R>, memory: Arc<M>, run: F) -> JobFn
where
    R: Send + Sync + ?Sized + 'static,
    M: Send + Sync + ?Sized + 'static,
    F: Fn(Arc<R>, Arc<M>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    Arc::new(move || -> BoxFuture<'static, ()> {
        let redis_port = Arc::clone(&redis);
        let memory_port = Arc::clone(&memory);
        Box::pin(run(redis_port, memory_port))
    })
}

fn spend_update_job(
    redis_pass: Arc<dyn SpendFlushPassPort>,
    memory_pass: Arc<dyn SpendFlushPassPort>,
    logs: Arc<dyn SpendLogsPort>,
    slot: SpendRuntimeSlot,
) -> JobFn {
    flush_job(redis_pass, memory_pass, move |redis_port, memory_port| {
        // update_spend asks use_redis_transaction_buffer on every run, as the writer's handler does
        let use_redis = slot
            .get()
            .is_some_and(|runtime| runtime.settings.use_redis_transaction_buffer);
        let logs_port = Arc::clone(&logs);
        async move {
            let redis = FlushPassAdapter(redis_port);
            let memory = FlushPassAdapter(memory_port);
            let logs_adapter = LogsAdapter(logs_port);
            let balance = SpendUpdateTransactionHandler::select(use_redis, &redis, &memory);
            let job = SpendUpdateJob {
                balance,
                logs: &logs_adapter,
            };
            if let Err(error) = job.update_spend().await {
                tracing::error!(%error, "the spend update job failed");
            }
        }
    })
}

struct BudgetResetDeps {
    settings: BudgetResetSettings,
    phases: Arc<dyn ResetPhasePort>,
    store: Arc<PostgresStore>,
    tasks: TaskTracker,
    manager: Arc<PodLockManager<SharedLockCache>>,
}

pub(super) fn budget_reset_factory(
    settings: BudgetResetSettings,
    phases: Arc<dyn ResetPhasePort>,
    store: Arc<PostgresStore>,
    tasks: TaskTracker,
) -> LockedJobFactory {
    Arc::new(move |lock| {
        let Some(manager) = shared_budget_manager(lock) else {
            return missing_identity_job();
        };
        let deps = Arc::new(BudgetResetDeps {
            settings: settings.clone(),
            phases: Arc::clone(&phases),
            store: Arc::clone(&store),
            tasks: tasks.clone(),
            manager,
        });
        deps_job(deps, |state| async move {
            run_budget_reset(state.as_ref()).await;
        })
    })
}

fn missing_identity_job() -> JobFn {
    Arc::new(|| {
        Box::pin(async {
            tracing::error!("the budget reset job could not create its pod identity");
        })
    })
}

async fn run_budget_reset(deps: &BudgetResetDeps) {
    let mut sweep = BudgetSweep {
        database: PostgresStore::clone(deps.store.as_ref()),
        settings: deps.settings.clone(),
        lock_manager: Some(Arc::clone(&deps.manager)),
        phases: PhasesAdapter(Arc::clone(&deps.phases)),
        tasks: deps.tasks.clone(),
    };
    if let Err(error) = sweep.reset_budget().await {
        tracing::error!(%error, "the budget reset job failed");
    }
}
