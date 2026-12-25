use std::sync::{Arc, Mutex, PoisonError, Weak};

use betterlite_context::local_ttl_cache::{CacheError, LocalTtlCache};
use betterlite_router::budget_windows::service::BudgetWindows;
use betterlite_router::routing_value_store::Clock;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use super::slot::{Context, Slot};
use super::{Installed, Runtime};
use crate::routing::routing_budget_state::routing_budget_state;

// a memory limiter over no budgets, recorded as started at the epoch, so a test outside the server sees what registered and released change
pub fn install_local(slot: &Slot) -> Result<(), CacheError> {
    let clock: Clock = Arc::new(|| 0.0_f64);
    let cache = LocalTtlCache::with_clock(None, None, None, 1024, Arc::clone(&clock))?;
    let runtime: Arc<Runtime> = routing_budget_state(
        BudgetWindows::default(),
        Arc::new(Mutex::new(cache)),
        None,
        Arc::clone(&clock),
    );
    let mut later = slot.later.lock().unwrap_or_else(PoisonError::into_inner);
    later.context = Some(Arc::new(Context {
        owner: Weak::new(),
        tasks: TaskTracker::new(),
        clock,
        wall: || 0_u64,
        database: TimeZoneDatabase::none(),
    }));
    slot.current.store(Some(Arc::new(Installed {
        runtime,
        providers: Arc::default(),
    })));
    drop(later);
    Ok(())
}
