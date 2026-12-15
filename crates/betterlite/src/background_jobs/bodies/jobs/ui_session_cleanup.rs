use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::ui_session_cleanup::manager::ExpiredUiSessionCleanupManager;
use betterlite_server_management::ui_session_cleanup::ports::{
    CleanupClock, DeletedKeyHook, VerificationTokenDeleter,
};
use betterlite_server_management::ui_session_cleanup::postgres::PostgresExpiredSessionKeys;

use super::super::super::inputs::LockedJobFactory;
use super::super::inputs::JobBodyInputs;
use super::super::locks::SharedSessionCleanupLock;
use super::super::ports::SpendLockManager;
use super::deps_job;
use crate::job_scheduler::JobFn;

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
