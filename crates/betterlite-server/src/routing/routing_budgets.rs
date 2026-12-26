pub(crate) mod applied;
pub mod logger;
pub mod observer;
mod providers;
mod registration;
mod shared;
pub(crate) mod tests;
mod view;

use arc_swap::{ArcSwap, ArcSwapOption};
use betterlite_config::provider_budget_view::ProviderBudgetConfig;
use betterlite_config::sections::budget_windows::Settings as BudgetSettings;
use betterlite_context::local_ttl_cache::LocalTtlCache;
use betterlite_provider::identity::spend_proxy::ProxySelection;
use betterlite_router::budget_increment::dual::DualWindowCache;
use betterlite_router::budget_increment::increment::BudgetIncrement;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_windows::service::{BudgetWindows, should_init_budget_limiter};
use betterlite_router::budget_windows::window::init_provider_budget_in_cache;
use betterlite_router::provider_budget_view::cache::SpendCache;
use betterlite_router::provider_budget_view::view::{ProviderBudgetReads, ProviderBudgetView};
use betterlite_router::routing_budget_state::service::RoutingBudgetState;
use betterlite_router::routing_budgets::{BudgetObserver, Filter};
use betterlite_router::routing_value_store::Clock;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use super::budget_windows::{PeriodParser, budget_windows};
use super::routing_budget_state::routing_budget_state;
use crate::spend::activity::deployments::ProviderResolution;
use crate::state::ServerState;
use providers::providers;
use view::{MemorySpend, RedisSpend};

pub type Runtime = RoutingBudgetState<RedisCacheWindow>;
// empty until startup or a later optional_pre_call_checks list installs the limiter, which then stays
#[derive(Default)]
pub struct Slot {
    active: ArcSwapOption<Installed>,
    // The router lends cache and provider references to its callback stage for the entire selection.
    borrowed: OnceCell<Arc<Installed>>,
    owner: Mutex<Option<Arc<dyn registration::Registration>>>,
    pending: Mutex<Option<registration::Changes>>,
}

pub struct Installed {
    pub runtime: Arc<Runtime>,
    pub providers: Providers,
}

#[derive(Default)]
pub struct Providers {
    resolution: ProviderResolution,
    selection: ProxySelection,
}

impl Installed {
    // RouterBudgetLimiting.async_filter_deployments over the installed windows and spend cache
    #[must_use]
    pub fn filter<'call>(
        &'call self,
        observer: Option<&'call dyn BudgetObserver>,
    ) -> Filter<'call> {
        Filter {
            windows: self.runtime.windows.load_full(),
            cache: self.runtime.increments.cache.as_ref(),
            providers: &self.providers,
            observer,
        }
    }
}

// _get_current_provider_spend and _get_current_provider_budget_reset_at over the windows BudgetLogger spends
#[must_use]
pub fn provider_reads(state: &ServerState) -> Option<Arc<dyn ProviderBudgetReads>> {
    let installed = state.routing_budgets.current()?;
    let runtime = &installed.runtime;
    let cache = &runtime.increments.cache;
    // the duration text is the window's own label, so the view reads the key the logger writes
    let provider_budget_config = runtime.windows.load().provider.as_ref().map(|providers| {
        providers
            .iter()
            .map(|(provider, budget)| {
                let config = ProviderBudgetConfig {
                    max_budget: budget.budget_limit,
                    budget_duration: budget.period.as_ref().map(|period| period.spec.clone()),
                };
                (provider.clone(), config)
            })
            .collect()
    });
    let redis = cache.redis.as_ref().map(|window| -> Arc<dyn SpendCache> {
        Arc::new(RedisSpend(RedisCacheWindow {
            cache: Arc::clone(&window.cache),
        }))
    });
    Some(Arc::new(ProviderBudgetView {
        provider_budget_config,
        redis,
        dual: Arc::new(MemorySpend {
            cache: Arc::clone(cache),
            clock: Arc::clone(&runtime.increments.clock),
        }),
    }))
}

// duration_in_seconds reads a month from the executor's clock and the cost service's time zone database, for startup and a later install alike
#[must_use]
pub(crate) fn period_inputs(state: &ServerState) -> (DateTime<Utc>, TimeZoneDatabase) {
    let now = i64::try_from((state.executor.clock)())
        .ok()
        .and_then(DateTime::from_timestamp_secs)
        .unwrap_or(DateTime::UNIX_EPOCH);
    let database = state.cost_service.service.as_ref().map_or_else(
        |_error| TimeZoneDatabase::none(),
        |service| service.database.clone(),
    );
    (now, database)
}

// Router.__init__ appends router_budget_limiting when the config lists it or a provider, tag or deployment budget exists
pub async fn install(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
    parser: PeriodParser<'_>,
    clock: Clock,
) {
    state
        .routing_budgets
        .attach(state, tasks, Arc::clone(&clock));
    let ids = config_ids(state);
    let sections = &state.config.sections;
    let gated = !sections.routing_budgets.enabled;
    if let Some(windows) = read_windows(&sections.budget_windows, &ids, parser, gated)
        && state.routing_budgets.begin()
    {
        fill(state, tasks, windows, clock).await;
    }
}

// the ids of the config's model_list rows, in the order the budget section lists their limits
fn config_ids(state: &ServerState) -> Vec<Option<&str>> {
    state
        .executor
        .deployments
        .iter()
        .map(|deployment| Some(deployment.model_id.as_str()))
        .collect()
}

// RouterBudgetLimiting.__init__ over the windows of its moment: seed the provider windows and sync until the server's tasks close; a filled slot keeps its limiter
async fn fill(state: &Arc<ServerState>, tasks: &TaskTracker, windows: BudgetWindows, clock: Clock) {
    let Some(runtime) = build(state, windows, clock).await else {
        tracing::debug!("the router budget limiter has no cache to count spend in");
        state.routing_budgets.finish(None);
        return;
    };
    let initial = runtime.windows.load_full();
    for (provider, budget) in initial.provider.iter().flatten() {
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
    let installed = Installed {
        runtime,
        providers: providers(state),
    };
    state.routing_budgets.finish(Some(Arc::new(installed)));
}

// _init_provider_budgets, _init_deployment_budgets and _init_tag_budgets over one model_list; a gated read builds nothing without a budget
fn read_windows(
    section: &BudgetSettings,
    ids: &[Option<&str>],
    parser: PeriodParser<'_>,
    gated: bool,
) -> Option<BudgetWindows> {
    let settings = budget_windows(section, ids, parser)
        .inspect_err(|error| tracing::warn!(%error, "budget configuration unavailable"))
        .ok()?;
    let limits = &settings.deployments;
    let providers = settings.provider_budget_config;
    let tags = settings.tag_budget_config;
    if gated && !should_init_budget_limiter(providers.as_ref(), tags.as_ref(), Some(limits)) {
        return None;
    }
    Some(BudgetWindows::new(providers, tags, limits))
}

async fn build(state: &ServerState, windows: BudgetWindows, clock: Clock) -> Option<Arc<Runtime>> {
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
