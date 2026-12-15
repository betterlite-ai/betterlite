use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::database_refresh::native::session_is_transport_error;
use betterlite_db::db_lifecycle::health::HealthChecker;
use betterlite_db::db_lifecycle::read_only::{ReadOnlyWriter, RecreateState};
use betterlite_db::db_lifecycle::views::{
    VIEW_SETUP_DEADLINE, VIEW_SETUP_POLL_INTERVAL, ViewSetup,
};
use betterlite_db::db_lifecycle::watchdog::{Watchdog, WatchdogSettings};
use betterlite_db::db_lifecycle::{
    DatabaseFailure, HealthFailureReporter, ProxyStateSink, TrackedTask,
};
use betterlite_db::postgres_store::errors::DbError;
use tokio_util::task::TaskTracker;

use self::postgres::PostgresLifecycle;
use self::reconnect::{LoggingReporter, PostgresReconnect};
use super::settings;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::proxy_state::ProxyState;

mod postgres;
mod reconnect;

type LifecycleViews = Arc<ViewSetup<PostgresLifecycle, HealthChecker<PostgresLifecycle>>>;
type LifecycleWatchdog = Arc<Watchdog<PostgresLifecycle, PostgresReconnect>>;

#[derive(Debug, thiserror::Error)]
pub enum LifecycleDatabaseError {
    #[error("the database lifecycle operation failed")]
    Database {
        #[from]
        source: DbError,
    },
    #[error("the database lifecycle operation timed out")]
    Timeout,
}

impl DatabaseFailure for LifecycleDatabaseError {
    fn is_connection_failure(&self) -> bool {
        match self {
            Self::Database { source } => session_is_transport_error(source),
            Self::Timeout => true,
        }
    }
}

pub struct LifecycleWorkers {
    views: LifecycleViews,
    watchdog: LifecycleWatchdog,
    tasks: TaskTracker,
}

pub struct DatabaseLifecycle {
    pub workers: LifecycleWorkers,
    pub state: Arc<ProxyState>,
}

impl DatabaseLifecycle {
    pub async fn stop(&self) {
        self.workers.watchdog.stop().await;
        if self.workers.views.task.stop().await {
            tracing::info!("Stopped the Prisma spend view setup task");
        }
        self.workers.tasks.close();
        self.workers.tasks.wait().await;
    }
}

fn start_views(
    config: &Config,
    database: &PostgresLifecycle,
    tasks: TaskTracker,
    reporter: Arc<dyn HealthFailureReporter>,
    sink: Arc<dyn ProxyStateSink>,
) -> LifecycleViews {
    let health = HealthChecker {
        database: database.clone(),
        reporter,
        tasks,
    };
    Arc::new(ViewSetup {
        database: database.clone(),
        health,
        sink,
        schema: config.sections.db_watchdog.database_schema.clone(),
        poll_interval: VIEW_SETUP_POLL_INTERVAL,
        deadline: VIEW_SETUP_DEADLINE,
        task: TrackedTask {
            handle: Mutex::new(None),
        },
    })
}

fn start_watchdog(
    config: &Config,
    database: &PostgresLifecycle,
    handle: &DatabaseHandle,
) -> LifecycleWatchdog {
    let reconnect = Arc::new(PostgresReconnect {
        store: Arc::clone(&handle.store),
    });
    let read_only = Arc::new(ReadOnlyWriter {
        reconnect: Arc::clone(&reconnect),
        cooldown: config.sections.auth_reconnect.cooldown,
        clock: SystemClock,
        state: Mutex::new(RecreateState::default()),
    });
    let section = &config.sections.db_watchdog;
    Arc::new(Watchdog {
        database: database.clone(),
        reconnect,
        read_only,
        settings: WatchdogSettings {
            enabled: section.enabled,
            interval: section.interval,
            probe_timeout: section.probe_timeout,
            reconnect_timeout: section.reconnect_timeout,
        },
        task: TrackedTask {
            handle: Mutex::new(None),
        },
    })
}

async fn startup_probe(
    database: PostgresLifecycle,
    reporter: Arc<dyn HealthFailureReporter>,
    tasks: TaskTracker,
) -> Option<LifecycleDatabaseError> {
    let checker = HealthChecker {
        database,
        reporter,
        tasks,
    };
    checker.run_health_check().await.err()
}

pub(super) async fn start(
    config: &Config,
    environment: &BTreeMap<String, String>,
    handle: &DatabaseHandle,
) -> (DatabaseLifecycle, Option<LifecycleDatabaseError>) {
    let tasks = TaskTracker::new();
    let state = Arc::new(ProxyState::default());
    let reporter: Arc<dyn HealthFailureReporter> = Arc::new(LoggingReporter);
    let database = PostgresLifecycle {
        store: Arc::clone(&handle.store),
        availability: Arc::clone(&handle.availability),
    };
    let views = start_views(
        config,
        &database,
        tasks.clone(),
        Arc::clone(&reporter),
        Arc::<ProxyState>::clone(&state),
    );
    let watchdog = start_watchdog(config, &database, handle);
    views.start(&tasks);
    watchdog.start(&tasks);
    let startup_failure = if settings::health_check_disabled(environment) {
        None
    } else {
        startup_probe(database, reporter, tasks.clone()).await
    };
    (
        DatabaseLifecycle {
            workers: LifecycleWorkers {
                views,
                watchdog,
                tasks,
            },
            state,
        },
        startup_failure,
    )
}
