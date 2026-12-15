use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::lock::TokioLock;
use betterlite_db::auth_reconnect::policy::AuthReconnect;
use betterlite_db::auth_reconnect::request::ReconnectHistory;
use betterlite_db::database_refresh::access::RefreshTrigger;
use betterlite_db::database_refresh::generation::{Observation, PoolGeneration};
use betterlite_db::database_refresh::native::{
    NativePool, NativePoolProvider, session_is_transport_error,
};
use betterlite_db::database_refresh::replacement::wait_for_pool_replacement;
use betterlite_db::db_lifecycle::health::{HealthChecker, HealthFailure};
use betterlite_db::db_lifecycle::read_only::{ReadOnlyWriter, RecreateState};
use betterlite_db::db_lifecycle::views::{
    VIEW_SETUP_DEADLINE, VIEW_SETUP_POLL_INTERVAL, ViewSetup,
};
use betterlite_db::db_lifecycle::watchdog::{Watchdog, WatchdogSettings};
use betterlite_db::db_lifecycle::{
    DatabaseFailure, HealthFailureReporter, LifecycleFuture, ProxyStateSink, TrackedTask,
};
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use secrecy::SecretString;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::postgres::PostgresLifecycle;
use self::reconnect::PostgresReconnect;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::proxy_state::ProxyState;

mod postgres;
mod reconnect;

pub(super) const LIFECYCLE_OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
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
    #[error("relation does not exist (42P01)")]
    MissingRelation(#[source] DriverError),
    #[error("relation already exists")]
    DuplicateRelation(#[source] DriverError),
    #[error("the database writer is still read-only")]
    ReadOnly,
}

impl DatabaseFailure for LifecycleDatabaseError {
    fn is_connection_failure(&self) -> bool {
        match self {
            Self::Database { source } => session_is_transport_error(source),
            Self::Timeout => true,
            Self::MissingRelation(_) | Self::DuplicateRelation(_) | Self::ReadOnly => false,
        }
    }
}

pub trait ProbeGeneration: Send + Sync {
    fn snapshot(&self) -> Observation<NativePool>;
    fn settle(&self, wait: Duration) -> LifecycleFuture<'_, ()>;
}

impl<T, C> ProbeGeneration for PoolGeneration<NativePoolProvider, T, C>
where
    T: RefreshTrigger,
    C: Error + Send + Sync + 'static,
{
    fn snapshot(&self) -> Observation<NativePool> {
        self.observe()
    }

    fn settle(&self, wait: Duration) -> LifecycleFuture<'_, ()> {
        Box::pin(wait_for_pool_replacement(self, wait))
    }
}

pub type WriterGeneration =
    Box<dyn FnOnce(Arc<NativePool>) -> Arc<dyn ProbeGeneration> + Send + Sync>;

pub struct LifecycleInputs {
    pub writer_generation: Option<WriterGeneration>,
    pub reader_generation: Option<Arc<dyn ProbeGeneration>>,
    pub reporter: Arc<dyn HealthFailureReporter>,
    pub clock: SystemClock,
    pub health_check_disabled: bool,
    pub reader: Option<Arc<PostgresStore>>,
}

struct Reports {
    cancel: CancellationToken,
    reporter: Arc<dyn HealthFailureReporter>,
}

impl HealthFailureReporter for Reports {
    fn report(&self, failure: HealthFailure) -> LifecycleFuture<'_, ()> {
        Box::pin(async move {
            let callback = self.reporter.report(failure);
            if let Some(Err(_elapsed)) = self
                .cancel
                .run_until_cancelled(timeout(LIFECYCLE_OPERATION_TIMEOUT, callback))
                .await
            {
                tracing::warn!("database health failure reporting timed out");
            }
        })
    }
}

pub struct LifecycleWorkers {
    cancel: CancellationToken,
    views: LifecycleViews,
    watchdog: LifecycleWatchdog,
    tasks: TaskTracker,
}

impl Drop for LifecycleWorkers {
    fn drop(&mut self) {
        for task in [&self.watchdog.task, &self.views.task] {
            let slot = task.handle.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(handle) = slot.as_ref() {
                handle.abort();
            }
        }
        self.cancel.cancel();
        self.tasks.close();
    }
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
        self.workers.cancel.cancel();
        self.workers.tasks.close();
        self.workers.tasks.wait().await;
    }
}

fn start_views(
    config: &Config,
    database: &PostgresLifecycle,
    tasks: TaskTracker,
    reporter: Reports,
    sink: Arc<dyn ProxyStateSink>,
) -> LifecycleViews {
    let health = HealthChecker {
        database: database.clone(),
        reporter: Arc::new(reporter),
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
    clock: SystemClock,
    url: Option<SecretString>,
) -> LifecycleWatchdog {
    let reconnect = Arc::new(PostgresReconnect {
        url,
        policy: AuthReconnect::new(
            database.clone(),
            config.sections.auth_reconnect,
            clock,
            TokioLock::default(),
            ReconnectHistory::default(),
        ),
    });
    let read_only = Arc::new(ReadOnlyWriter {
        reconnect: Arc::clone(&reconnect),
        cooldown: config.sections.auth_reconnect.cooldown,
        clock,
        state: Mutex::new(RecreateState::default()),
    });
    let section = &config.sections.db_watchdog;
    Arc::new(Watchdog {
        database: PostgresLifecycle {
            probe_timeout: section.probe_timeout,
            ..database.clone()
        },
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

pub(super) async fn start(
    config: &Config,
    inputs: LifecycleInputs,
    handle: &DatabaseHandle,
    writer: Option<&Arc<NativePool>>,
    url: Option<SecretString>,
) -> (DatabaseLifecycle, Option<LifecycleDatabaseError>) {
    let tasks = TaskTracker::new();
    let state = Arc::new(ProxyState::default());
    let cancel = CancellationToken::new();
    let database = PostgresLifecycle {
        cancel: cancel.clone(),
        store: Arc::clone(&handle.store),
        availability: Arc::clone(&handle.availability),
        reader: inputs.reader,
        generation: inputs
            .writer_generation
            .zip(writer)
            .map(|(bind, pool)| bind(Arc::clone(pool))),
        reader_generation: inputs.reader_generation,
        probe_timeout: LIFECYCLE_OPERATION_TIMEOUT,
    };
    let reports = Reports {
        cancel,
        reporter: inputs.reporter,
    };
    let sink: Arc<dyn ProxyStateSink> = Arc::<ProxyState>::clone(&state);
    let views = start_views(config, &database, tasks.clone(), reports, sink);
    let watchdog = start_watchdog(config, &database, inputs.clock, url);
    let workers = LifecycleWorkers {
        cancel: database.cancel,
        views,
        watchdog,
        tasks,
    };
    workers.views.start(&workers.tasks);
    workers.watchdog.start(&workers.tasks);
    let startup_failure = if inputs.health_check_disabled {
        None
    } else {
        workers.views.health.run_health_check().await.err()
    };
    (DatabaseLifecycle { workers, state }, startup_failure)
}
