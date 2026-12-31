use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::WindowCounters;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::model_rate_limits::deployment::model;
use betterlite_router::router_core::services::{StoredCosts, UsageV2};
use betterlite_router::router_observations::logged::deployment_usage;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_groups::group::PRIORITY_STRATEGY;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::RoutingValueStore;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallError};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_v2_accounting::deployment::DeploymentFacts;
use betterlite_router::usage_v2_accounting::error::RpmLimitExceeded;
use betterlite_router_ports::router_caches::RouterCaches;
use chrono::{DateTime, Utc};

use crate::routing::latency_observations::latency_settings;
use crate::routing::routing_value_store::wall_clock;
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::routing::usage_v2_accounting::resolve;

mod tests;

pub struct StrategyState {
    pub least_busy: Option<Arc<LeastBusy>>,
    pub latency: Option<Arc<LatencyObservations>>,
    pub usage: Option<Arc<RoutingValueStore>>,
    pub usage_v2: Option<Arc<UsageV2>>,
    pub cost: Option<Arc<StoredCosts>>,
    pub checks: Vec<Arc<dyn DeploymentPreCallCheck>>,
}

pub(crate) fn needed(config: &Config) -> BTreeSet<RoutingStrategy> {
    let mut strategies = BTreeSet::from([strategy_from_config(
        config.router_settings.routing_strategy,
    )]);
    if let Some(settings) = &config.sections.routing_groups {
        for group in &settings.groups {
            if group.routing_strategy == PRIORITY_STRATEGY {
                continue;
            }
            // The group parser reports invalid names when the router installs its catalog.
            if let Ok(strategy) = RoutingStrategy::parse(&group.routing_strategy) {
                strategies.insert(strategy);
            }
        }
    }
    strategies
}

impl StrategyState {
    pub(crate) fn build(
        config: &Config,
        strategies: &BTreeSet<RoutingStrategy>,
        least_busy: Option<Arc<LeastBusy>>,
        caches: &RouterCaches,
        remote: Option<Arc<RoutingStateStore>>,
    ) -> Self {
        let mut state = Self {
            least_busy,
            latency: None,
            usage: None,
            usage_v2: None,
            cost: None,
            checks: Vec::new(),
        };
        if strategies.contains(&RoutingStrategy::LatencyBasedRouting) {
            state.latency = Some(Arc::new(LatencyObservations {
                settings: latency_settings(&config.sections.latency_observations),
                store: Arc::clone(&caches.local),
                clock: wall_clock(),
            }));
        }
        if strategies.contains(&RoutingStrategy::UsageBasedRouting) {
            state.usage = Some(Arc::clone(&caches.local));
        }
        if strategies.contains(&RoutingStrategy::UsageBasedRoutingV2) {
            state.install_usage_v2(config, &caches.local, remote);
        }
        if strategies.contains(&RoutingStrategy::CostBasedRouting) {
            let windows = WindowCounters {
                counters: Arc::clone(&caches.counters),
                values: Arc::clone(&caches.local),
            };
            state.cost = Some(Arc::new(CostRouter::new(
                windows,
                Arc::new(SystemTime::now),
            )));
        }
        state
    }

    fn install_usage_v2(
        &mut self,
        config: &Config,
        local: &Arc<RoutingValueStore>,
        remote: Option<Arc<RoutingStateStore>>,
    ) {
        let sections = &config.sections;
        let settings = resolve(&sections.usage_v2_accounting, &sections.routing_state);
        let counters = RouterCounters::new(settings.counters, Arc::clone(local), remote);
        let accounting = Arc::new(UsageV2 {
            ttl: settings.ttl,
            counters: Arc::new(counters),
        });
        if strategy_from_config(config.router_settings.routing_strategy)
            == RoutingStrategy::UsageBasedRoutingV2
        {
            self.checks.push(Arc::new(UsageV2PreCall {
                accounting: Arc::clone(&accounting),
                clock: Utc::now,
            }));
        }
        self.usage_v2 = Some(accounting);
    }
}

struct UsageV2PreCall {
    accounting: Arc<UsageV2>,
    clock: fn() -> DateTime<Utc>,
}

fn facts(deployment: &DeploymentSpec) -> DeploymentFacts<'_> {
    DeploymentFacts {
        model_id: deployment.id().unwrap_or_default(),
        model: model(deployment).unwrap_or_default(),
        limits: deployment_usage(deployment, &deployment.model_info),
        num_retries: match deployment.extra.get("num_retries") {
            Some(Json::Number(number)) => number.as_i64(),
            None
            | Some(Json::Null | Json::Text(_) | Json::Bool(_) | Json::List(_) | Json::Object(_)) => {
                None
            }
        },
    }
}

fn limited(deployment: &DeploymentFacts<'_>) -> PreCallError {
    PreCallError::RateLimited {
        deployment_id: deployment.model_id.to_owned(),
        status: RpmLimitExceeded::STATUS_CODE,
    }
}

#[async_trait]
impl DeploymentPreCallCheck for UsageV2PreCall {
    fn check(&self, deployment: &DeploymentSpec, _request: &JsonMap) -> Result<(), PreCallError> {
        let selected = facts(deployment);
        self.accounting
            .pre_call_now(&selected, (self.clock)())
            .map_err(|_error| limited(&selected))
    }

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        _request: &JsonMap,
    ) -> Result<(), PreCallError> {
        let selected = facts(deployment);
        self.accounting
            .pre_call(&selected, (self.clock)())
            .await
            .map_err(|_error| limited(&selected))
    }
}
