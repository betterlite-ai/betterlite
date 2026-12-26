use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::WindowCounters;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::router_observations::logged::deployment_usage;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::RoutingValueStore;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallError};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_routing::window::UsageWindows;
use betterlite_router::usage_v2_accounting::UsageV2Accounting;
use betterlite_router::usage_v2_accounting::deployment::DeploymentFacts;
use betterlite_router::usage_v2_accounting::error::RpmLimitExceeded;
use chrono::Utc;

use super::rpm::windows::CacheWindows;
use crate::routing::latency_observations::latency_settings;
use crate::routing::routing_value_store::wall_clock;
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::routing::{least_busy, usage_v2_accounting};

mod tests;

// The router cache every selector is built over: its memory tier, its Redis tier, its batched counters and the cache the usage windows live in
pub struct StrategyStores<'stores> {
    pub local: &'stores Arc<RoutingValueStore>,
    pub remote: Option<&'stores Arc<RoutingStateStore>>,
    pub counters: &'stores Arc<RouterCounters<RoutingStateStore>>,
    pub cache: &'stores Arc<DualCache<LocalMemoryOps>>,
}

// routing_strategy_init and _init_routing_groups: one selector per strategy the router or a routing group routes with, all over the one router cache
pub struct StrategyState {
    pub least_busy: Option<Arc<LeastBusy>>,
    pub latency: Option<Arc<LatencyObservations>>,
    pub usage: Option<Arc<dyn UsageWindows + Send + Sync>>,
    pub usage_v2: Option<Arc<UsageV2Accounting<RoutingStateStore>>>,
    pub cost: Option<Arc<CostRouter<WindowCounters<RoutingStateStore>>>>,
    // router_settings.routing_strategy, the only selector that registers its pre-call check
    pub strategy: RoutingStrategy,
}

impl StrategyState {
    // the cache keys name the model group, so one selector per strategy serves the router and every group that shares its strategy
    #[must_use]
    pub fn from_config(config: &Config, stores: &StrategyStores<'_>) -> Self {
        let strategy = strategy_from_config(config.router_settings.routing_strategy);
        let needed = routed_strategies(config, strategy);
        let usage = needed.contains(&RoutingStrategy::UsageBasedRouting).then(
            || -> Arc<dyn UsageWindows + Send + Sync> {
                Arc::new(CacheWindows {
                    cache: Arc::clone(stores.cache),
                    local_only: false,
                })
            },
        );
        Self {
            least_busy: needed
                .contains(&RoutingStrategy::LeastBusy)
                .then(|| least_busy::build(config))
                .flatten(),
            latency: needed
                .contains(&RoutingStrategy::LatencyBasedRouting)
                .then(|| latency(config))
                .flatten(),
            usage,
            usage_v2: needed
                .contains(&RoutingStrategy::UsageBasedRoutingV2)
                .then(|| usage_v2(config, stores)),
            cost: needed
                .contains(&RoutingStrategy::CostBasedRouting)
                .then(|| cost(stores)),
            strategy,
        }
    }

    // routing_strategy_pre_call_checks: a routing group builds its selector with register_callbacks=False, so only the router's own v2 selector checks
    #[must_use]
    pub fn pre_call_checks(&self) -> Vec<Arc<dyn DeploymentPreCallCheck>> {
        if self.strategy != RoutingStrategy::UsageBasedRoutingV2 {
            return Vec::new();
        }
        self.usage_v2
            .iter()
            .map(|accounting| -> Arc<dyn DeploymentPreCallCheck> {
                Arc::new(UsageV2PreCall {
                    accounting: Arc::clone(accounting),
                })
            })
            .collect()
    }

    // the v2 selector batches its writes through counters of its own, which run their sync loop beside the router's
    #[must_use]
    pub fn v2_counters(&self) -> Option<Arc<RouterCounters<RoutingStateStore>>> {
        self.usage_v2
            .as_ref()
            .map(|accounting| Arc::clone(&accounting.counters))
    }
}

// the router's routing_strategy and each routing group's own; a priority group names no strategy with a selector
fn routed_strategies(config: &Config, strategy: RoutingStrategy) -> Vec<RoutingStrategy> {
    let mut routed = vec![strategy];
    let groups = config
        .sections
        .routing_groups
        .iter()
        .flat_map(|settings| &settings.groups);
    for group in groups {
        if let Ok(grouped) = RoutingStrategy::parse(&group.routing_strategy) {
            routed.push(grouped);
        }
    }
    routed
}

// LowestLatencyLoggingHandler over the router cache, with the routing args it was given or the ones it declares
fn latency(config: &Config) -> Option<Arc<LatencyObservations>> {
    let settings = latency_settings(&config.sections.latency_observations);
    match LatencyObservations::new(settings, wall_clock()) {
        Ok(observations) => Some(Arc::new(observations)),
        Err(error) => {
            tracing::error!(%error, "the latency routing samples cannot be kept");
            None
        }
    }
}

// LowestTPMLoggingHandler_v2(router_cache, routing_args): its own batched counters over the router cache's two tiers
fn usage_v2(
    config: &Config,
    stores: &StrategyStores<'_>,
) -> Arc<UsageV2Accounting<RoutingStateStore>> {
    let resolved = usage_v2_accounting::resolve(
        &config.sections.usage_v2_accounting,
        &config.sections.routing_state,
    );
    let counters = RouterCounters::new(
        resolved.counters,
        Arc::clone(stores.local),
        stores.remote.map(Arc::clone),
    );
    Arc::new(UsageV2Accounting {
        counters: Arc::new(counters),
        ttl: resolved.ttl,
    })
}

// LowestCostLoggingHandler(router_cache): the minute windows the router's counters keep in the cache's memory tier
fn cost(stores: &StrategyStores<'_>) -> Arc<CostRouter<WindowCounters<RoutingStateStore>>> {
    let windows = WindowCounters {
        counters: Arc::clone(stores.counters),
        values: Arc::clone(stores.local),
    };
    Arc::new(CostRouter::new(windows, Arc::new(SystemTime::now)))
}

// LowestTPMLoggingHandler_v2.pre_call_check and async_pre_call_check, over the counters the v2 strategy arm reads
pub struct UsageV2PreCall {
    pub accounting: Arc<UsageV2Accounting<RoutingStateStore>>,
}

#[async_trait]
impl DeploymentPreCallCheck for UsageV2PreCall {
    fn check(&self, deployment: &DeploymentSpec, _request: &JsonMap) -> Result<(), PreCallError> {
        let checked = self.accounting.pre_call_now(&facts(deployment), Utc::now());
        refusal(deployment, checked)
    }

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        _request: &JsonMap,
    ) -> Result<(), PreCallError> {
        let checked = self
            .accounting
            .pre_call(&facts(deployment), Utc::now())
            .await;
        refusal(deployment, checked)
    }
}

// model_info.id, litellm_params.model, the rpm limits (pre_call_check reads the deployment's own model_info) and its num_retries
fn facts(deployment: &DeploymentSpec) -> DeploymentFacts<'_> {
    let model = match deployment.litellm_params.get("model") {
        Some(Json::Text(model)) => model.as_str(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => "",
    };
    let num_retries = match deployment.extra.get("num_retries") {
        Some(Json::Number(retries)) => retries.as_i64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    DeploymentFacts {
        model_id: deployment.id().unwrap_or_default(),
        model,
        limits: deployment_usage(deployment, &deployment.model_info),
        num_retries,
    }
}

// a deployment over its rpm limit raises the 429 the router cools it for
fn refusal(
    deployment: &DeploymentSpec,
    checked: Result<(), RpmLimitExceeded>,
) -> Result<(), PreCallError> {
    checked.map_err(|_exceeded| PreCallError::RateLimited {
        deployment_id: deployment.id().unwrap_or_default().to_owned(),
        status: RpmLimitExceeded::STATUS_CODE,
    })
}
