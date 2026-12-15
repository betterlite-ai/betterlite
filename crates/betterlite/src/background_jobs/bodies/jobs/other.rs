use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use betterlite_config::sections::budget_reset::BudgetResetSettings as RotationResetSettings;
use betterlite_config::sections::key_rotation::Settings as KeyRotationSettings;
use betterlite_config::spend_storage::retention::cleanup_settings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_retention::batches::SpendLogCleanup;
use betterlite_db::spend_retention::runner::clock::SystemCleanupClock;
use betterlite_db::spend_retention::runner::job::SpendLogCleanupJob;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_server_management::key_rotation::manager::KeyRotationManager;
use betterlite_server_management::key_rotation::ports::{
    KeyRegenerator, RotatedHook, RotationClock,
};
use betterlite_server_management::key_rotation::postgres::PostgresRotationStore;
use betterlite_server_management::model_alerts::fallback_stats::FallbackStatsAlerts;
use betterlite_server_management::ui_session_cleanup::manager::ExpiredUiSessionCleanupManager;
use betterlite_server_management::ui_session_cleanup::ports::{
    CleanupClock, DeletedKeyHook, VerificationTokenDeleter,
};
use betterlite_server_management::ui_session_cleanup::postgres::PostgresExpiredSessionKeys;
use betterlite_server_ops::periodic_reloads::PeriodicReloadChecks;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use jiff::tz::TimeZoneDatabase;

use super::super::super::inputs::{CurrentGeneralSettings, LockedJobFactory};
use super::super::super::ports::SpendLockManager;
use super::super::adapters::{
    AlertSenderAdapter, DurationAdapter, FallbackSourceAdapter, PartitionsAdapter, RowsAdapter,
    cleanup_general_settings,
};
use super::super::inputs::JobBodyInputs;
use super::super::locks::{SharedCleanupJobLock, SharedRotationLock, SharedSessionCleanupLock};
use super::super::ports::{FallbackMetricPort, ModelAlertPort, PartitionPort, ReloadRowsPort};
use crate::job_scheduler::{BoxFuture, JobFn};
use crate::scheduled_job_stagger::FALLBACK_STATS_JOB_ID;

const FALLBACK_LOCK_TTL_SECONDS: i64 = 3600;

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

pub(in crate::background_jobs::bodies) fn periodic_reload_job(
    reloads: Arc<PeriodicReloads>,
    sources: ReloadSources,
    rows: Arc<dyn ReloadRowsPort>,
    settings: CurrentGeneralSettings,
) -> JobFn {
    Arc::new(move || {
        let tick_reloads = Arc::clone(&reloads);
        let tick_sources = sources.clone();
        let tick_rows = Arc::clone(&rows);
        let tick_settings = Arc::clone(&settings);
        Box::pin(async move {
            let checks = PeriodicReloadChecks {
                reloads: tick_reloads,
                sources: tick_sources,
            };
            let rows_adapter = RowsAdapter(tick_rows);
            let general_settings = tick_settings();
            checks
                .check_periodic_reloads(&rows_adapter, &general_settings)
                .await;
        })
    })
}

pub(in crate::background_jobs::bodies) fn fallback_stats_factory(
    source: Arc<dyn FallbackMetricPort>,
    sender: Arc<dyn ModelAlertPort>,
) -> LockedJobFactory {
    Arc::new(move |lock| {
        let first_source = Arc::clone(&source);
        let first_sender = Arc::clone(&sender);
        let first_lock = Arc::clone(&lock);
        Arc::new(move || {
            let job_source = Arc::clone(&first_source);
            let job_sender = Arc::clone(&first_sender);
            let job_lock = Arc::clone(&first_lock);
            Box::pin(async move {
                run_fallback_stats(job_source, job_sender, job_lock).await;
            })
        })
    })
}

async fn run_fallback_stats(
    source: Arc<dyn FallbackMetricPort>,
    sender: Arc<dyn ModelAlertPort>,
    lock: Arc<dyn SpendLockManager>,
) {
    if lock
        .acquire_lock(
            FALLBACK_STATS_JOB_ID,
            Some(FALLBACK_LOCK_TTL_SECONDS),
            false,
        )
        .await
        == Some(false)
    {
        return;
    }
    let alerts = FallbackStatsAlerts {
        source: FallbackSourceAdapter(source),
        sender: AlertSenderAdapter(sender),
    };
    alerts.send_fallback_stats().await;
}

struct RotationDeps {
    store: Arc<PostgresStore>,
    regenerator: Arc<dyn KeyRegenerator>,
    hook: Arc<dyn RotatedHook>,
    settings: KeyRotationSettings,
    reset: RotationResetSettings,
    clock: Arc<dyn RotationClock>,
    timezones: TimeZoneDatabase,
}

pub(in crate::background_jobs::bodies) fn key_rotation_factory(
    inputs: &JobBodyInputs,
) -> LockedJobFactory {
    let factory_deps = Arc::new(RotationDeps {
        store: Arc::clone(&inputs.database.store),
        regenerator: Arc::clone(&inputs.key_regenerator),
        hook: Arc::clone(&inputs.rotated_hook),
        settings: inputs.key_rotation_settings.clone(),
        reset: inputs.rotation_reset_settings.clone(),
        clock: Arc::clone(&inputs.rotation_clock),
        timezones: inputs.timezones.clone(),
    });
    Arc::new(move |lock| rotation_job(Arc::clone(&factory_deps), lock))
}

fn rotation_job(deps: Arc<RotationDeps>, lock: Arc<dyn SpendLockManager>) -> JobFn {
    deps_job(deps, move |state| {
        let job_lock = Arc::clone(&lock);
        async move {
            run_rotation_job(state.as_ref(), job_lock).await;
        }
    })
}

async fn run_rotation_job(deps: &RotationDeps, lock: Arc<dyn SpendLockManager>) {
    let rows = PostgresRotationStore {
        store: deps.store.as_ref(),
    };
    let shared = SharedRotationLock { shared: lock };
    let manager = KeyRotationManager {
        due_keys: &rows,
        deprecated: &rows,
        schedule: &rows,
        lock: Some(&shared),
        regenerator: deps.regenerator.as_ref(),
        hook: deps.hook.as_ref(),
        clock: deps.clock.as_ref(),
        settings: &deps.settings,
        reset: &deps.reset,
        database: &deps.timezones,
    };
    manager.process_rotations().await;
}

struct UiCleanupDeps {
    store: Arc<PostgresStore>,
    deleter: Arc<dyn VerificationTokenDeleter>,
    hook: Arc<dyn DeletedKeyHook>,
    clock: Arc<dyn CleanupClock>,
    batch_size: i64,
    lease: Arc<dyn SpendLockManager>,
}

pub(in crate::background_jobs::bodies) fn ui_cleanup_factory(
    store: Arc<PostgresStore>,
    deleter: Arc<dyn VerificationTokenDeleter>,
    hook: Arc<dyn DeletedKeyHook>,
    clock: Arc<dyn CleanupClock>,
    batch_size: i64,
) -> LockedJobFactory {
    Arc::new(move |lock| {
        let deps = Arc::new(UiCleanupDeps {
            store: Arc::clone(&store),
            deleter: Arc::clone(&deleter),
            hook: Arc::clone(&hook),
            clock: Arc::clone(&clock),
            batch_size,
            lease: lock,
        });
        deps_job(deps, |state| async move {
            run_ui_cleanup(state.as_ref()).await;
        })
    })
}

async fn run_ui_cleanup(deps: &UiCleanupDeps) {
    let rows = PostgresExpiredSessionKeys {
        store: deps.store.as_ref(),
    };
    let shared = SharedSessionCleanupLock {
        shared: Arc::clone(&deps.lease),
    };
    let manager = ExpiredUiSessionCleanupManager {
        rows: &rows,
        lock: Some(&shared),
        deleter: deps.deleter.as_ref(),
        hook: deps.hook.as_ref(),
        clock: deps.clock.as_ref(),
        batch_size: deps.batch_size,
    };
    if let Err(error) = manager.cleanup_expired_keys().await {
        tracing::error!(%error, "expired UI session key cleanup failed");
    }
}

struct CleanupJobDeps {
    store: Arc<PostgresStore>,
    lock: Arc<dyn SpendLockManager>,
    current_settings: CurrentGeneralSettings,
    environment: BTreeMap<String, String>,
    partitions: Arc<dyn PartitionPort>,
    registry: Arc<CollectorRegistry>,
    timezone: Option<String>,
    timezones: TimeZoneDatabase,
}

impl CleanupJobDeps {
    fn from_inputs(inputs: &JobBodyInputs) -> Self {
        Self {
            store: Arc::clone(&inputs.database.store),
            lock: Arc::clone(&inputs.spend_lock),
            current_settings: Arc::clone(&inputs.current_general_settings),
            environment: inputs.environment.clone(),
            partitions: Arc::clone(&inputs.cleanup_partitions),
            registry: Arc::clone(&inputs.prometheus_registry),
            timezone: inputs.cleanup_timezone.clone(),
            timezones: inputs.timezones.clone(),
        }
    }
}

pub(in crate::background_jobs::bodies) fn cleanup_job(inputs: &JobBodyInputs) -> JobFn {
    let cleanup_deps = Arc::new(CleanupJobDeps::from_inputs(inputs));
    deps_job(cleanup_deps, |deps| async move {
        run_cleanup_job(deps.as_ref()).await;
    })
}

async fn run_cleanup_job(deps: &CleanupJobDeps) {
    let general = cleanup_general_settings(&(deps.current_settings)());
    let settings = match cleanup_settings(general, &deps.environment) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "the spend log cleanup settings could not be loaded");
            return;
        }
    };
    let durations = DurationAdapter {
        timezone: deps.timezone.clone(),
        database: deps.timezones.clone(),
    };
    let cleanup = SpendLogCleanup::new(
        settings,
        SystemCleanupClock,
        durations,
        PartitionsAdapter(Arc::clone(&deps.partitions)),
        Some(SharedCleanupJobLock {
            shared: Arc::clone(&deps.lock),
        }),
    );
    let job = SpendLogCleanupJob::new(
        Arc::new(cleanup),
        PostgresStore::clone(deps.store.as_ref()),
        Arc::clone(&deps.registry),
    );
    if let Err(error) = job.run().await {
        tracing::error!(%error, "the spend log cleanup job failed");
    }
}
