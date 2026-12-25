pub mod logger;
mod shared;
mod tests;
mod view;

use arc_swap::ArcSwap;
use betterlite_config::provider_budget_view::ProviderBudgetConfig;
use betterlite_context::local_ttl_cache::LocalTtlCache;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::identity::spend_proxy::{
    DeploymentIdentity, ProxySelection, deployment_provider,
};
use betterlite_router::budget_increment::dual::DualWindowCache;
use betterlite_router::budget_increment::increment::BudgetIncrement;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_windows::service::{BudgetWindows, should_init_budget_limiter};
use betterlite_router::budget_windows::window::init_provider_budget_in_cache;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::provider_budget_view::cache::SpendCache;
use betterlite_router::provider_budget_view::view::{ProviderBudgetReads, ProviderBudgetView};
use betterlite_router::routing_budget_state::service::RoutingBudgetState;
use betterlite_router::routing_budgets::{Filter, Observation, ProviderLookup};
use betterlite_router::routing_value_store::Clock;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use super::budget_windows::{PeriodParser, budget_windows};
use super::routing_budget_state::routing_budget_state;
use crate::spend::activity::deployments::{
    DeploymentProviders as _, LiveDeployments, ProviderResolution,
};
use crate::state::ServerState;
use view::{MemorySpend, RedisSpend};

pub type Runtime = RoutingBudgetState<RedisCacheWindow>;
pub type Slot = OnceCell<Option<Arc<Installed>>>;

pub struct Installed {
    pub runtime: Arc<Runtime>,
    pub providers: Providers,
}

#[derive(Default)]
pub struct Providers {
    resolution: ProviderResolution,
    selection: ProxySelection,
}

#[must_use]
pub fn filter<'call>(
    state: &'call ServerState,
    observer: Option<Observation<'call>>,
) -> Option<Filter<'call>> {
    let installed = state.routing_budgets.get()?.as_ref()?;
    Some(Filter {
        windows: installed.runtime.windows.load_full(),
        cache: installed.runtime.increments.cache.as_ref(),
        providers: &installed.providers,
        observer,
    })
}

// _get_current_provider_spend and _get_current_provider_budget_reset_at over the windows BudgetLogger spends
#[must_use]
pub fn provider_reads(state: &ServerState) -> Option<Arc<dyn ProviderBudgetReads>> {
    let installed = state.routing_budgets.get()?.as_ref()?;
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
            let windows = runtime.windows.load_full();
            for (provider, budget) in windows.provider.iter().flatten() {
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
            Some(Arc::new(Installed {
                runtime,
                providers: providers(state),
            }))
        })
        .await;
}

fn providers(state: &ServerState) -> Providers {
    let config = &state.config;
    let proxy = &config.sections.proxy_provider_options;
    Providers {
        selection: ProxySelection {
            environment: proxy.environment_use_litellm_proxy,
            global: proxy.global_use_litellm_proxy,
        },
        resolution: ProviderResolution {
            catalog: Arc::clone(&state.shared.bundled_catalog),
            known_model_names: config
                .model_list
                .iter()
                .map(|row| row.model_name.clone())
                .collect(),
            // Only custom_provider_map registers prefixes. B10006 owns that setting.
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            environment: state.shared.environment.clone(),
            globals: GlobalCredentials::from(config),
            policies: ProviderPolicies::default(),
        },
    }
}

impl ProviderLookup for Providers {
    fn lookup(&self, deployments: &[DeploymentSpec]) -> Vec<Option<String>> {
        if !deployments
            .iter()
            .any(|row| row.litellm_params.contains_key("api_base"))
        {
            let context = self.resolution.context();
            return deployments
                .iter()
                .map(|row| {
                    let identity = DeploymentIdentity::from_litellm_params(&row.litellm_params);
                    deployment_provider(&identity, self.selection, &context)
                })
                .collect();
        }
        // Live spend attribution reads by ID, but budget candidates can have missing or duplicate IDs.
        let mut catalog = DeploymentCatalog::default();
        for (index, row) in deployments.iter().enumerate() {
            catalog.id_index.insert(index.to_string(), index);
            catalog.models.push(row.clone());
        }
        let live = LiveDeployments {
            catalog: CatalogHandle::from_pointee(catalog),
            resolution: self.resolution.clone(),
            selection: self.selection,
        };
        live.catalog
            .load_full()
            .id_index
            .keys()
            .map(|key| live.provider_for(key).ok().flatten())
            .collect()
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
        windows: ArcSwap::from_pointee(windows),
        sync: Mutex::default(),
        flushes: TaskTracker::new(),
    }))
}
