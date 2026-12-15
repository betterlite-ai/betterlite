use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::spend_storage::retention::cleanup_settings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_retention::batches::SpendLogCleanup;
use betterlite_db::spend_retention::batches::deadline::MonotonicClock;
use betterlite_db::spend_retention::runner::clock::CleanupClock;
use betterlite_db::spend_retention::runner::job::SpendLogCleanupJob;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use jiff::tz::TimeZoneDatabase;
use tokio::time::Instant;

use super::super::super::inputs::CurrentGeneralSettings;
use super::super::super::ports::SpendLockManager;
use super::super::adapters::{DurationAdapter, PartitionsAdapter};
use super::super::inputs::JobBodyInputs;
use super::super::locks::SharedJobLock;
use super::super::ports::PartitionPort;
use super::deps_job;
use crate::job_scheduler::JobFn;

pub(in crate::background_jobs::bodies) struct SharedCleanupClock(
    pub(in crate::background_jobs::bodies) Arc<dyn CleanupClock>,
);

impl MonotonicClock for SharedCleanupClock {
    fn now(&self) -> Instant {
        self.0.now()
    }
}

impl CleanupClock for SharedCleanupClock {
    fn utc_now(&self) -> chrono::DateTime<chrono::Utc> {
        self.0.utc_now()
    }
}

struct CleanupJobDeps {
    store: Arc<PostgresStore>,
    lock: Arc<dyn SpendLockManager>,
    current_settings: CurrentGeneralSettings,
    environment: BTreeMap<String, String>,
    partitions: Arc<dyn PartitionPort>,
    clock: Arc<dyn CleanupClock>,
    registry: Arc<CollectorRegistry>,
    timezone: Option<String>,
    timezones: TimeZoneDatabase,
}

pub(in crate::background_jobs::bodies) fn cleanup_job(inputs: &JobBodyInputs) -> JobFn {
    let cleanup_deps = Arc::new(CleanupJobDeps {
        store: Arc::clone(&inputs.database.store),
        lock: Arc::clone(&inputs.spend_lock),
        current_settings: Arc::clone(&inputs.current_general_settings),
        environment: inputs.environment.clone(),
        partitions: Arc::clone(&inputs.cleanup_partitions),
        clock: Arc::clone(&inputs.cleanup_clock),
        registry: Arc::clone(&inputs.prometheus_registry),
        timezone: inputs.cleanup_timezone.clone(),
        timezones: inputs.timezones.clone(),
    });
    deps_job(cleanup_deps, |deps| async move {
        run_cleanup_job(deps.as_ref()).await;
    })
}

async fn run_cleanup_job(deps: &CleanupJobDeps) {
    let resolved = JsonValue::Object((deps.current_settings)().resolved().into_iter().collect());
    let general = match serde_json::from_value(resolved) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "the spend log cleanup settings could not be deserialized");
            return;
        }
    };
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
        clock: Arc::clone(&deps.clock),
    };
    let cleanup = SpendLogCleanup::new(
        settings,
        SharedCleanupClock(Arc::clone(&deps.clock)),
        durations,
        PartitionsAdapter(Arc::clone(&deps.partitions)),
        Some(SharedJobLock(Arc::clone(&deps.lock))),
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
