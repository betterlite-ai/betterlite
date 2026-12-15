use std::future::Future;
use std::sync::Arc;

use betterlite_db::budget_sweep::BudgetSweep;
use betterlite_db::budget_sweep::settings::BudgetResetSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::spend_flush::redis::jobs::{DailyTagSpendFlush, SpendUpdateJob};
use betterlite_db::spend_flush::redis::leader::dispatch::SpendUpdateTransactionHandler;
use betterlite_server::spend::runtime::SpendRuntime;
use tokio_util::task::TaskTracker;

use self::other::{
    cleanup_job, deps_job, fallback_stats_factory, key_rotation_factory, periodic_reload_job,
    ui_cleanup_factory,
};
use super::super::inputs::{BackgroundJobHandles, LockedJobFactory};
use super::super::ports::StartTask;
use super::adapters::{FlushPassAdapter, LogsAdapter, PhasesAdapter, TagAdapter};
use super::inputs::JobBodyInputs;
use super::locks::{SharedLockCache, shared_budget_manager};
use super::ports::{ResetPhasePort, SpendFlushPassPort, SpendLogsPort};
use crate::job_scheduler::{BoxFuture, JobFn};

mod other;

pub(super) fn job_handles(inputs: JobBodyInputs) -> BackgroundJobHandles {
    let (update_spend, update_daily_tag_spend, spend_logs_monitor) = spend_handles(&inputs);
    let key_rotation = key_rotation_factory(&inputs);
    let cleanup = cleanup_job(&inputs);
    BackgroundJobHandles {
        budget_reset: budget_reset_factory(
            inputs.budget_reset_settings,
            inputs.budget_phases,
            Arc::clone(&inputs.database.store),
            inputs.tasks.clone(),
        ),
        update_spend,
        update_daily_tag_spend,
        spend_logs_monitor,
        periodic_reload: periodic_reload_job(
            inputs.periodic_reloads,
            inputs.reload_sources,
            inputs.reload_rows,
            Arc::clone(&inputs.current_general_settings),
        ),
        fallback_stats: fallback_stats_factory(inputs.fallback_metric, inputs.model_alert),
        key_rotation,
        ui_session_cleanup: ui_cleanup_factory(
            Arc::clone(&inputs.database.store),
            inputs.ui_deleter,
            inputs.deleted_key_hook,
            inputs.ui_cleanup_clock,
            inputs.ui_cleanup_batch_size,
        ),
        cleanup,
    }
}

fn spend_handles(inputs: &JobBodyInputs) -> (JobFn, JobFn, Option<StartTask>) {
    let runtime = inputs.spend_runtime.as_ref();
    let use_redis = runtime.is_some_and(|rt| rt.settings.use_redis_transaction_buffer);
    let logs = Arc::clone(&inputs.spend_flush.logs);
    let update_spend = spend_update_job(
        Arc::clone(&inputs.spend_flush.redis_pass),
        Arc::clone(&inputs.spend_flush.memory_pass),
        Arc::clone(&logs),
        use_redis,
    );
    let update_daily_tag_spend = flush_job(
        Arc::clone(&inputs.spend_flush.redis_tags),
        Arc::clone(&inputs.spend_flush.memory_tags),
        move |redis_port, memory_port| {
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
        monitor_start(runtime, logs),
    )
}

fn monitor_start(
    slot: Option<&Arc<SpendRuntime>>,
    logs: Arc<dyn SpendLogsPort>,
) -> Option<StartTask> {
    let runtime = slot?;
    if runtime.settings.writer.disable_spend_logs != Some(false) {
        return None;
    }
    let owned = Arc::clone(runtime);
    let service = Arc::new(LogsAdapter(logs));
    Some(Arc::new(move || {
        if let Err(error) = owned.monitor.start(
            Arc::clone(&service),
            Arc::clone(&owned.logs),
            owned.settings.monitor,
        ) {
            tracing::warn!(%error, "the spend log size monitor did not start");
        }
    }))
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
    use_redis: bool,
) -> JobFn {
    flush_job(redis_pass, memory_pass, move |redis_port, memory_port| {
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

fn budget_reset_factory(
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
