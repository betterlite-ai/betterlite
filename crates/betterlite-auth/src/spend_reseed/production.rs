use std::sync::{Arc, Mutex};
use std::time::Instant;

use betterlite_db::database_failures::gate::{
    DbLookupStallTracker, LoopBoundSemaphore, SystemClock as GateSystemClock,
};
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use crate::budget_primitives::window_start::DurationParser;
use crate::model_budget_limiter::clock::SystemClock as BudgetSystemClock;
use crate::spend_reseed::locks::LockRegistry;
use crate::spend_reseed::reseed::SpendCounterReseed;
use crate::spend_reseed::sql::SqlSpendCounterRows;

const RESEED_LOCKS: i64 = 1_000;
const RESEED_GATE_SLOTS: usize = 25;
const RESEED_DEADLINE_SECONDS: f64 = 5.0_f64;

#[must_use]
pub fn production_reseed(
    store: PostgresStore,
    durations: Arc<dyn DurationParser + Send + Sync>,
    tasks: TaskTracker,
) -> SpendCounterReseed<SqlSpendCounterRows> {
    SpendCounterReseed {
        rows: Some(Arc::new(SqlSpendCounterRows::from(store))),
        locks: LockRegistry::from(RESEED_LOCKS),
        clock: Box::new(BudgetSystemClock {
            started: Instant::now(),
        }),
        durations,
        tasks,
        gate: Arc::new(LoopBoundSemaphore {
            value: RESEED_GATE_SLOTS,
            slot: Mutex::new(None),
        }),
        stall_tracker: Arc::new(DbLookupStallTracker {
            clock: GateSystemClock,
            last_hit: Mutex::new(None),
        }),
        deadline_seconds: RESEED_DEADLINE_SECONDS,
    }
}
