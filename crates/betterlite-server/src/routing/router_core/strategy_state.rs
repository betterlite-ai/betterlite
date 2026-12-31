use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::settings::Settings;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::model_rate_limits::deployment::model;
use betterlite_router::router_core::services::{StoredCosts, UsageV2};
use betterlite_router::router_observations::logged::deployment_usage;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_groups::group::PRIORITY_STRATEGY;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::RoutingValueStore;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallError};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_v2_accounting::deployment::DeploymentFacts;
use betterlite_router::usage_v2_accounting::error::RpmLimitExceeded;
use betterlite_router_ports::router_caches::RouterCaches;
use chrono::{DateTime, Utc};

use crate::routing::latency_observations::latency_settings;
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::routing::usage_v2_accounting::{Resolved, resolve};

mod switch;
mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Startup,
    Running,
}

pub struct StrategyState {
    caches: RouterCaches,
    remote: Option<Arc<RoutingStateStore>>,
    busy: Option<Arc<LeastBusy>>,
    latency_settings: Settings,
    accounting: Resolved,
    phase: Mutex<Phase>,
    pub least_busy: OnceCell<Arc<LeastBusy>>,
    pub latency: OnceCell<Arc<LatencyObservations>>,
    pub usage: OnceCell<Arc<RoutingValueStore>>,
    pub usage_v2: OnceCell<Arc<UsageV2>>,
    pub cost: OnceCell<Arc<StoredCosts>>,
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
        let sections = &config.sections;
        let mut state = Self {
            caches: caches.clone(),
            remote,
            busy: least_busy,
            latency_settings: latency_settings(&sections.latency_observations),
            accounting: resolve(&sections.usage_v2_accounting, &sections.routing_state),
            phase: Mutex::new(Phase::Startup),
            least_busy: OnceCell::new(),
            latency: OnceCell::new(),
            usage: OnceCell::new(),
            usage_v2: OnceCell::new(),
            cost: OnceCell::new(),
            checks: Vec::new(),
        };
        for strategy in strategies {
            state.install(*strategy, Phase::Startup);
        }
        if strategy_from_config(config.router_settings.routing_strategy)
            == RoutingStrategy::UsageBasedRoutingV2
            && let Some(accounting) = state.usage_v2.get()
        {
            state.checks.push(Arc::new(UsageV2PreCall {
                accounting: Arc::clone(accounting),
                clock: Utc::now,
            }));
        }
        state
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
