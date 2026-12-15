use std::sync::Arc;

use betterlite_config::sections::budget_reset::BudgetResetSettings as RotationResetSettings;
use betterlite_config::sections::key_rotation::Settings as KeyRotationSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::key_rotation::manager::KeyRotationManager;
use betterlite_server_management::key_rotation::ports::{
    KeyRegenerator, RotatedHook, RotationClock,
};
use betterlite_server_management::key_rotation::postgres::PostgresRotationStore;
use jiff::tz::TimeZoneDatabase;

use super::super::super::inputs::LockedJobFactory;
use super::super::inputs::JobBodyInputs;
use super::super::locks::SharedRotationLock;
use super::super::ports::SpendLockManager;
use super::deps_job;
use crate::job_scheduler::JobFn;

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
