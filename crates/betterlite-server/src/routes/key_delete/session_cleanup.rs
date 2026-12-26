use std::sync::Arc;

use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_server_management::jobs::interval::{
    Registration, ScheduledJob, register, spawn_interval_job,
};
use betterlite_server_management::key_delete::error::KeyDeleteError;
use betterlite_server_management::ui_session_cleanup::delete::KeyDeleteDeletion;
use betterlite_server_management::ui_session_cleanup::lock::PodLockCleanupLock;
use betterlite_server_management::ui_session_cleanup::manager::ExpiredUiSessionCleanupManager;
use betterlite_server_management::ui_session_cleanup::ports::SystemCleanupClock;
use betterlite_server_management::ui_session_cleanup::postgres::PostgresExpiredSessionKeys;
use betterlite_server_management::ui_session_cleanup::registration::CLEANUP_NAMES;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::deps::{DeletePorts, KeyDeleteState, delete_ports};
use crate::routes::key_update::events::KeyEventDispatch;
use crate::state::ServerState;

mod tests;

// _initialize_expired_ui_session_key_cleanup_background_job: true with a database runs one cleanup per interval until shutdown.
#[cfg_attr(test, mutants::skip)]
pub(super) fn install(
    server: &Arc<ServerState>,
    deps: &Arc<KeyDeleteState>,
    tasks: &TaskTracker,
    shutdown: &CancellationToken,
) {
    let settings = server.config.sections.ui_session_cleanup;
    let job = ScheduledJob {
        names: &CLEANUP_NAMES,
        enabled: settings.enabled,
        interval_seconds: settings.interval_seconds,
        has_database: deps.database.is_some(),
    };
    match register(&job) {
        Registration::Ready => {}
        Registration::Disabled | Registration::MissingDatabase | Registration::Failed(_) => {
            return;
        }
    }
    let job_server = Arc::clone(server);
    let job_deps = Arc::clone(deps);
    let tick = move || {
        let tick_server = Arc::clone(&job_server);
        let tick_deps = Arc::clone(&job_deps);
        async move {
            match cleanup_tick(&tick_server, &tick_deps) {
                Ok(cleanup) => cleanup.run().await,
                Err(error) => tracing::error!(%error, "expired UI session key cleanup failed"),
            }
        }
    };
    if spawn_interval_job(tick, settings.interval_seconds, tasks, shutdown).is_none() {
        tracing::warn!("the expired UI session key cleanup job could not be scheduled");
    }
}

// What one cleanup cycle reads: the expired rows, the shared spend lock, the /key/delete ports and their deleted-key event.
pub(super) struct CleanupTick<'run> {
    rows: PostgresExpiredSessionKeys<'run>,
    pub(super) lock: PodLockCleanupLock<'run, RedisLockCache>,
    ports: DeletePorts<'run>,
    hook: &'run KeyEventDispatch,
    batch_size: i64,
}

// LiteLLM hands the cleanup the spend writer's one pod lock manager, so the cycle locks with the server's shared spend lock.
#[cfg_attr(test, mutants::skip)]
pub(super) fn cleanup_tick<'run>(
    server: &'run ServerState,
    deps: &'run KeyDeleteState,
) -> Result<CleanupTick<'run>, KeyDeleteError> {
    let ports = delete_ports(deps)?;
    Ok(CleanupTick {
        rows: PostgresExpiredSessionKeys {
            store: ports.tables.stores.writer.as_ref(),
        },
        lock: PodLockCleanupLock {
            manager: server.shared.model_sync.spend_lock.as_ref(),
        },
        ports,
        hook: deps.events.as_ref(),
        batch_size: server.config.sections.ui_session_cleanup.batch_size,
    })
}

impl CleanupTick<'_> {
    // cleanup_expired_keys: B777's delete over the route's ports, then the deleted-key event the route dispatches.
    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn run(&self) {
        let deleter = KeyDeleteDeletion {
            tables: &self.ports.tables,
            jwt: self.ports.jwt,
            invalidation: &self.ports.invalidation,
            groups: &self.ports.groups,
        };
        let manager = ExpiredUiSessionCleanupManager {
            rows: &self.rows,
            lock: Some(&self.lock),
            deleter: &deleter,
            hook: self.hook,
            clock: &SystemCleanupClock,
            batch_size: self.batch_size,
        };
        if let Err(error) = manager.cleanup_expired_keys().await {
            tracing::error!(%error, "expired UI session key cleanup failed");
        }
    }
}
