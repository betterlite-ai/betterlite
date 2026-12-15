use std::collections::BTreeMap;
use std::sync::Arc;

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
use super::super::adapters::{DurationAdapter, PartitionsAdapter, cleanup_general_settings};
use super::super::inputs::JobBodyInputs;
use super::super::locks::SharedCleanupJobLock;
use super::super::ports::{PartitionPort, SpendLockManager};
use super::deps_job;
use crate::job_scheduler::JobFn;

struct SharedCleanupClock(Arc<dyn CleanupClock>);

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
    let general = match cleanup_general_settings(&(deps.current_settings)()) {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{DateTime, Utc};
    use tokio::time::Instant;

    use super::{CleanupClock, MonotonicClock, SharedCleanupClock};

    struct FixedClock {
        monotonic: Instant,
        wall: DateTime<Utc>,
    }

    impl MonotonicClock for FixedClock {
        fn now(&self) -> Instant {
            self.monotonic
        }
    }

    impl CleanupClock for FixedClock {
        fn utc_now(&self) -> DateTime<Utc> {
            self.wall
        }
    }

    #[test]
    fn shared_cleanup_clock_forwards_both_readings() {
        let monotonic = Instant::now();
        let wall = DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        let fixed = FixedClock { monotonic, wall };
        let clock = SharedCleanupClock(Arc::new(fixed));
        assert_eq!(clock.now(), monotonic);
        assert_eq!(clock.utc_now(), wall);
    }
}
