mod shared;
mod tests;

use betterlite_context::local_ttl_cache::LocalTtlCache;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::identity::spend_proxy::ProxySelection;
use betterlite_router::budget_increment::dual::DualWindowCache;
use betterlite_router::budget_increment::increment::BudgetIncrement;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_windows::service::{BudgetWindows, should_init_budget_limiter};
use betterlite_router::budget_windows::window::init_provider_budget_in_cache;
use betterlite_router::routing_budget_state::service::RoutingBudgetState;
use betterlite_router::routing_budgets::{Filter, Observation};
use betterlite_router::routing_value_store::Clock;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use super::budget_windows::{PeriodParser, budget_windows};
use super::routing_budget_state::routing_budget_state;
use crate::spend::activity::deployments::ProviderResolution;
use crate::state::ServerState;

pub type Runtime = RoutingBudgetState<RedisCacheWindow>;
pub type Slot = OnceCell<Option<Installed>>;

pub struct Installed {
    pub runtime: Arc<Runtime>,
    pub providers: ProviderResolution,
}

#[must_use]
pub fn filter<'call>(
    state: &'call ServerState,
    observer: Option<Observation<'call>>,
) -> Option<Filter<'call>> {
    let installed = state.routing_budgets.get()?.as_ref()?;
    let proxy = &state.config.sections.proxy_provider_options;
    Some(Filter {
        windows: &installed.runtime.windows,
        cache: installed.runtime.increments.cache.as_ref(),
        resolution: installed.providers.context(),
        selection: ProxySelection {
            environment: proxy.environment_use_litellm_proxy,
            global: proxy.global_use_litellm_proxy,
        },
        observer,
    })
}

pub(crate) async fn install(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
    parser: PeriodParser<'_>,
    clock: Clock,
) {
    state
        .routing_budgets
        .get_or_init(|| async {
            let runtime = build(state, parser, clock).await?;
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
            Some(Installed {
                runtime,
                providers: providers(state),
            })
        })
        .await;
}

fn providers(state: &ServerState) -> ProviderResolution {
    let config = &state.config;
    ProviderResolution {
        catalog: Arc::clone(&state.shared.bundled_catalog),
        known_model_names: config
            .model_list
            .iter()
            .map(|row| row.model_name.clone())
            .collect(),
        custom_providers: config
            .sections
            .provider_resolution
            .deployments
            .iter()
            .flatten()
            .cloned()
            .collect(),
        registry: JSONProviderRegistry::load(),
        environment: state.shared.environment.clone(),
        globals: GlobalCredentials::from(config),
        policies: ProviderPolicies::default(),
    }
}

fn configured(state: &ServerState, parser: PeriodParser<'_>) -> Option<BudgetWindows> {
    let config = &state.config.sections;
    let ids: Vec<_> = state
        .executor
        .deployments
        .iter()
        .map(|deployment| Some(deployment.model_id.as_str()))
        .collect();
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

async fn build(
    state: &ServerState,
    parser: PeriodParser<'_>,
    clock: Clock,
) -> Option<Arc<Runtime>> {
    let windows = configured(state, parser)?;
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
