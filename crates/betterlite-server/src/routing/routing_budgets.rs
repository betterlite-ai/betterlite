pub(crate) mod applied;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
mod later;
mod limits;
pub mod logger;
pub mod observer;
mod providers;
mod shared;
pub mod slot;
mod start;
pub(crate) mod tests;
mod view;

use betterlite_config::provider_budget_view::ProviderBudgetConfig;
use betterlite_config::sections::budget_windows::Settings as BudgetSettings;
use betterlite_provider::identity::spend_proxy::ProxySelection;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_windows::service::{BudgetWindows, should_init_budget_limiter};
use betterlite_router::provider_budget_view::cache::SpendCache;
use betterlite_router::provider_budget_view::view::{ProviderBudgetReads, ProviderBudgetView};
use betterlite_router::routing_budget_state::service::RoutingBudgetState;
use betterlite_router::routing_budgets::{BudgetObserver, Filter};
use betterlite_router::routing_value_store::Clock;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use std::sync::{Arc, PoisonError};
use tokio_util::task::TaskTracker;

use super::budget_windows::{PeriodParser, budget_windows};
use crate::spend::activity::deployments::ProviderResolution;
use crate::state::ServerState;
use limits::catalog_limits;
use slot::Context;
use start::{finish, launch};
use view::{MemorySpend, RedisSpend};

pub type Runtime = RoutingBudgetState<RedisCacheWindow>;

pub struct Installed {
    pub runtime: Arc<Runtime>,
    pub providers: Arc<Providers>,
}

#[derive(Default)]
pub struct Providers {
    resolution: ProviderResolution,
    selection: ProxySelection,
}

impl Installed {
    // RouterBudgetLimiting.async_filter_deployments over the windows loaded now, so a deployment sync mid-call changes nothing
    #[must_use]
    pub fn filter<'call>(&self, observer: Option<&'call dyn BudgetObserver>) -> Filter<'call> {
        let cache = Arc::clone(&self.runtime.increments.cache);
        let providers = Arc::clone(&self.providers);
        Filter {
            windows: self.runtime.windows.load_full(),
            cache,
            providers,
            observer,
        }
    }
}

// _get_current_provider_spend and _get_current_provider_budget_reset_at over the windows BudgetLogger spends
#[must_use]
pub fn provider_reads(state: &ServerState) -> Option<Arc<dyn ProviderBudgetReads>> {
    let installed = state.routing_budgets.current.load_full()?;
    let runtime = &installed.runtime;
    let cache = &runtime.increments.cache;
    let windows = runtime.windows.load_full();
    // the duration text is the window's own label, so the view reads the key the logger writes
    let provider_budget_config = windows.provider.as_ref().map(|providers| {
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

// Router.__init__ over the config's budgets; it records what a later list or deployment needs to start the limiter
pub(crate) async fn install(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
    database: TimeZoneDatabase,
    clock: Clock,
) {
    let slot = &state.routing_budgets;
    let mut later = slot.later.lock().unwrap_or_else(PoisonError::into_inner);
    if later.context.is_some() {
        return;
    }
    let context = Arc::new(Context {
        owner: Arc::downgrade(state),
        tasks: tasks.clone(),
        clock: Arc::clone(&clock),
        wall: state.executor.clock,
        database,
    });
    later.context = Some(Arc::clone(&context));
    let gated = !state.config.sections.routing_budgets.enabled;
    let Some(windows) = router_windows(state, context.parser(), gated) else {
        return;
    };
    later.queued = Some(IndexMap::new());
    drop(later);
    let built = launch(state, tasks, windows, clock).await;
    let _stored = finish(slot, built);
}

// Router.__init__ appends router_budget_limiting when the config lists it or a provider, tag or deployment budget exists; the startup model sync adds the database deployments before the server state exists, so their budgets join the config's as add_deployment would add them, and a database row whose duration does not parse loses only its own budget
fn router_windows(
    state: &ServerState,
    parser: PeriodParser<'_>,
    gated: bool,
) -> Option<BudgetWindows> {
    let catalog = catalog_limits(state, parser);
    let section = &state.config.sections.budget_windows;
    let ids = config_ids(state);
    let Some(mut windows) = read_windows(section, &ids, parser, gated) else {
        let budgeted = catalog
            .iter()
            .any(|limits| limits.max_budget.is_some() && limits.period.is_some());
        return budgeted.then(|| BudgetWindows::new(None, None, &catalog));
    };
    for limits in &catalog {
        windows.register_deployment_budget(limits);
    }
    Some(windows)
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
