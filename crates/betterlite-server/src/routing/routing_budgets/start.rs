use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arc_swap::ArcSwap;
use betterlite_context::local_ttl_cache::LocalTtlCache;
use betterlite_router::budget_increment::dual::DualWindowCache;
use betterlite_router::budget_increment::increment::BudgetIncrement;
use betterlite_router::budget_windows::service::BudgetWindows;
use betterlite_router::budget_windows::window::init_provider_budget_in_cache;
use betterlite_router::routing_value_store::Clock;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use super::slot::{Edit, Slot};
use super::{Installed, Runtime, providers, shared};
use crate::routing::routing_budget_state::routing_budget_state;
use crate::state::ServerState;

// RouterBudgetLimiting.__init__: the provider windows seeded and the periodic sync started, with the final flush owed to the server tracker
pub(super) async fn launch(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
    windows: BudgetWindows,
    clock: Clock,
) -> Option<Installed> {
    let runtime = runtime(state, windows, clock).await?;
    let seeded = runtime.windows.load_full();
    for (provider, budget) in seeded.provider.iter().flatten() {
        init_provider_budget_in_cache(
            runtime.increments.cache.as_ref(),
            provider,
            budget,
            (runtime.increments.clock)(),
        )
        .await;
    }
    runtime.start();
    let server = tasks.clone();
    let owner = Arc::downgrade(state);
    let pending = Arc::clone(&runtime);
    let _shutdown = tasks.spawn(async move {
        while !server.is_closed() && owner.upgrade().is_some() {
            sleep(Duration::from_millis(50)).await;
        }
        if let Err(error) = pending.shutdown().await {
            tracing::warn!(%error, "final budget flush failed");
        }
    });
    Some(Installed {
        runtime,
        providers: providers(state),
    })
}

// the install stores what it built once the edits queued meanwhile are in; with nothing built the queue clears for the next deployment
pub(super) fn finish(slot: &Slot, installed: Option<Installed>) -> Option<Arc<Installed>> {
    let mut later = slot.later.lock().unwrap_or_else(PoisonError::into_inner);
    let queued = later.queued.take();
    let built = Arc::new(installed?);
    for (model_id, edit) in queued.into_iter().flatten() {
        match edit {
            Edit::Sync(limits) => built.runtime.sync_deployment(&limits),
            Edit::Release => built.runtime.unregister_deployment(&model_id),
        }
    }
    slot.current.store(Some(Arc::clone(&built)));
    drop(later);
    Some(built)
}

async fn runtime(
    state: &ServerState,
    windows: BudgetWindows,
    clock: Clock,
) -> Option<Arc<Runtime>> {
    let local = &state.config.sections.local_ttl_cache;
    let local_cache = LocalTtlCache::with_clock(
        None,
        local.global_ttl,
        None,
        local.global_max_item_kib,
        Arc::clone(&clock),
    )
    .inspect_err(|error| tracing::warn!(%error, "budget cache unavailable"))
    .ok()?;
    let memory = Arc::new(Mutex::new(local_cache));
    if let Some(redis) = shared::connect(state).await {
        return Some(routing_budget_state(windows, memory, redis, clock));
    }
    let cache = Arc::new(DualWindowCache {
        memory,
        redis: None,
    });
    Some(Arc::new(Runtime {
        increments: BudgetIncrement {
            cache,
            clock,
            queue: Arc::default(),
            flush_lock: Arc::default(),
        },
        windows: ArcSwap::from_pointee(windows),
        sync: Mutex::default(),
        flushes: TaskTracker::new(),
    }))
}
