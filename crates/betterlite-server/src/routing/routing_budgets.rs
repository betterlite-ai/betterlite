#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
mod later;
mod limits;
pub mod logger;
mod shared;
pub mod slot;
mod start;
mod tests;
mod view;

use betterlite_config::provider_budget_view::ProviderBudgetConfig;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::identity::spend_proxy::{
    DeploymentIdentity, ProxySelection, deployment_provider,
};
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_windows::service::{BudgetWindows, should_init_budget_limiter};
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::provider_budget_view::cache::SpendCache;
use betterlite_router::provider_budget_view::view::{ProviderBudgetReads, ProviderBudgetView};
use betterlite_router::routing_budget_state::service::RoutingBudgetState;
use betterlite_router::routing_budgets::{Filter, Observation, ProviderLookup};
use betterlite_router::routing_value_store::Clock;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};
use tokio_util::task::TaskTracker;

use super::budget_windows::{PeriodParser, budget_windows};
use crate::spend::activity::deployments::{
    DeploymentProviders as _, LiveDeployments, ProviderResolution,
};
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

// RouterBudgetLimiting.async_filter_deployments over the limiter installed when the selection starts
#[must_use]
pub fn filter<'call>(
    state: &ServerState,
    observer: Option<Observation<'call>>,
) -> Option<Filter<'call>> {
    let installed = state.routing_budgets.current.load_full()?;
    let cache = Arc::clone(&installed.runtime.increments.cache);
    let providers = Arc::clone(&installed.providers);
    Some(Filter {
        windows: installed.runtime.windows.load_full(),
        cache,
        providers,
        observer,
    })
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

// Router.__init__ over the config's budgets; it records what a deployment added later needs to start the limiter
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
    let Some(windows) = startup_windows(state, context.parser()) else {
        return;
    };
    later.queued = Some(IndexMap::new());
    drop(later);
    let built = launch(state, tasks, windows, clock).await;
    let _stored = finish(slot, built);
}

// the startup model sync adds the database deployments before the server state exists, so their budgets join the config's as add_deployment would add them
fn startup_windows(state: &ServerState, parser: PeriodParser<'_>) -> Option<BudgetWindows> {
    let catalog = catalog_limits(state, parser);
    let Some(mut windows) = configured(state, parser) else {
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
