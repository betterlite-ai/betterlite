mod shared;
mod tests;

use betterlite_context::local_ttl_cache::LocalTtlCache;
use betterlite_router::budget_increment::dual::DualWindowCache;
use betterlite_router::budget_increment::increment::BudgetIncrement;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_windows::service::{BudgetWindows, should_init_budget_limiter};
use betterlite_router::budget_windows::window::init_provider_budget_in_cache;
use betterlite_router::routing_budget_state::service::RoutingBudgetState;
use betterlite_router::routing_budgets::{Filter, Observation};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use super::budget_windows::{PeriodParser, budget_windows};
use super::routing_budget_state::routing_budget_state;
use super::routing_value_store::wall_clock;
use crate::state::ServerState;

pub type Runtime = RoutingBudgetState<RedisCacheWindow>;
pub type Slot = OnceCell<Option<Arc<Runtime>>>;

#[must_use]
pub fn filter<'call>(
    state: &'call ServerState,
    observer: Option<Observation<'call>>,
) -> Option<Filter<'call>> {
    let runtime = state.routing_budgets.get()?.as_ref()?;
    Some(Filter {
        windows: &runtime.windows,
        cache: runtime.increments.cache.as_ref(),
        catalog: &state.shared.bundled_catalog,
        observer,
    })
}

pub(crate) async fn install(state: &Arc<ServerState>, tasks: &TaskTracker) {
    state
        .routing_budgets
        .get_or_init(|| async {
            let runtime = build(state).await?;
            for (provider, budget) in runtime.windows.provider.iter().flatten() {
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
            Some(runtime)
        })
        .await;
}

fn configured(state: &ServerState) -> Option<BudgetWindows> {
    let config = &state.config.sections;
    let ids: Vec<_> = state
        .executor
        .deployments
        .iter()
        .map(|deployment| Some(deployment.model_id.as_str()))
        .collect();
    let parser = PeriodParser {
        now: Utc::now(),
        timezone: None,
        database: &TimeZoneDatabase::from_env(),
    };
    let settings = budget_windows(&config.budget_windows, &ids, parser)
        .inspect_err(|error| tracing::warn!(%error, "budget configuration unavailable"))
        .ok()?;
    let limits = &settings.deployments;
    let providers = settings.provider_budget_config;
    let tags = settings.tag_budget_config;
    if !config.routing_budgets.enabled
        && !should_init_budget_limiter(providers.as_ref(), tags.as_ref(), Some(limits))
    {
        return None;
    }
    Some(BudgetWindows::new(providers, tags, limits))
}

async fn build(state: &ServerState) -> Option<Arc<Runtime>> {
    let windows = configured(state)?;
    let clock = wall_clock();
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
        windows,
        sync: Mutex::default(),
        flushes: TaskTracker::new(),
    }))
}
