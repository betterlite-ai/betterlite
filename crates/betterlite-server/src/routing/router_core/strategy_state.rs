use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::WindowCounters;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::settings::Settings;
use betterlite_router::router_core::services::KeptDispatch;
use betterlite_router::router_observations::logged::deployment_usage;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallError};
use betterlite_router::strategy_dispatch::args::LatencyArgs;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_v2_accounting::UsageV2Accounting;
use betterlite_router::usage_v2_accounting::deployment::DeploymentFacts;
use betterlite_router::usage_v2_accounting::error::RpmLimitExceeded;
use betterlite_router_ports::router_caches::RouterCaches;
use tokio::sync::OnceCell;

use super::rpm::Clock;
use crate::routing::latency_observations::latency_settings;
use crate::routing::routing_value_store::wall_clock;
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::routing::usage_v2_accounting::resolve;

mod switch;
mod tests;

// The selectors routing_strategy_init and _init_routing_groups build: one per strategy kind, since every selector keys Router.cache by model group
pub struct StrategyState {
    // Completion and single-call adapters over this runtime must see the same last applied settings.
    pub kept: Arc<Mutex<Option<KeptDispatch>>>,
    pub caches: RouterCaches,
    // the server's RoutingState holds the one in-flight store, which pass-through selection reads too
    pub least_busy: AtomicBool,
    pub latency: Option<Arc<LatencyObservations>>,
    // the latency service a runtime routing_strategy switch built when startup built none, kept after its strategy retires
    pub switched_latency: OnceCell<Arc<LatencyObservations>>,
    // LowestTPMLoggingHandler keeps its windows in Router.cache's own map values, which the rpm check's window view already reads
    pub usage: AtomicBool,
    pub usage_v2: Option<Arc<UsageV2Accounting<RoutingStateStore>>>,
    pub switched_usage_v2: OnceCell<UsageV2Accounting<RoutingStateStore>>,
    pub cost: OnceCell<Arc<CostRouter<WindowCounters<RoutingStateStore>>>>,
    // _replace_routing_groups registers a group's selector in litellm.callbacks too, and the class-name dedup keeps one v2 check
    pub pre_call: Option<Arc<UsageV2PreCall>>,
}

impl StrategyState {
    // Router.__init__: the configured strategy's selector, then each routing group's, over the tiers the routing Runtime opened
    #[must_use]
    pub fn build(
        config: &Config,
        caches: &RouterCaches,
        remote: Option<&Arc<RoutingStateStore>>,
        clock: Clock,
    ) -> Self {
        let configured = strategy_from_config(config.router_settings.routing_strategy);
        let kinds = strategy_kinds(config, configured);
        let usage_v2 = kinds
            .contains(&RoutingStrategy::UsageBasedRoutingV2)
            .then(|| usage_v2_accounting(config, caches, remote));
        let pre_call = usage_v2.as_ref().map(|accounting| {
            Arc::new(UsageV2PreCall {
                accounting: Arc::clone(accounting),
                clock,
            })
        });
        Self {
            kept: Arc::new(Mutex::new(None)),
            caches: caches.clone(),
            least_busy: AtomicBool::new(kinds.contains(&RoutingStrategy::LeastBusy)),
            latency: kinds
                .contains(&RoutingStrategy::LatencyBasedRouting)
                .then(|| latency_observations(config))
                .flatten(),
            switched_latency: OnceCell::new(),
            usage: AtomicBool::new(kinds.contains(&RoutingStrategy::UsageBasedRouting)),
            switched_usage_v2: OnceCell::new(),
            cost: OnceCell::new_with(
                kinds
                    .contains(&RoutingStrategy::CostBasedRouting)
                    .then(|| cost_router(caches)),
            ),
            usage_v2,
            pre_call,
        }
    }

    // routing_strategy_pre_call_checks: the checks the registered strategy selectors run, before the optional ones
    #[must_use]
    pub fn pre_call_checks(&self) -> Vec<Arc<dyn DeploymentPreCallCheck>> {
        let mut checks: Vec<Arc<dyn DeploymentPreCallCheck>> = Vec::new();
        if let Some(check) = &self.pre_call {
            checks.push(Arc::<UsageV2PreCall>::clone(check));
        }
        checks
    }

    // the latency service startup built, else the one a switch built after it
    #[must_use]
    pub fn latency_service(&self) -> Option<&LatencyObservations> {
        self.latency
            .as_deref()
            .or_else(|| self.switched_latency.get().map(Arc::as_ref))
    }

    // LowestLatencyLoggingHandler(router_cache, routing_args): the samples outlive the selector, so a later one reads them
    fn build_latency(&self, arguments: LatencyArgs) {
        if self.latency_service().is_some() {
            return;
        }
        let settings = Settings {
            ttl_seconds: arguments.ttl_seconds,
            lowest_latency_buffer: arguments.lowest_latency_buffer,
            max_latency_list_size: i64::from(arguments.max_latency_list_size),
            ttft_percentile: arguments.ttft_percentile,
        };
        match LatencyObservations::new(settings, wall_clock()) {
            // only an empty cell takes it, so a concurrent switch that built one first keeps its own
            Ok(service) => {
                if self.switched_latency.set(Arc::new(service)).is_err() {
                    tracing::debug!(
                        "a concurrent switch built the latency routing samples cache first"
                    );
                }
            }
            Err(error) => {
                tracing::error!(%error, "the latency routing samples cache cannot be built");
            }
        }
    }
}

// the configured strategy and each routing group's; a group strategy no selector serves, such as priority, adds none
fn strategy_kinds(config: &Config, configured: RoutingStrategy) -> BTreeSet<RoutingStrategy> {
    let mut kinds = BTreeSet::from([configured]);
    let Some(groups) = config.sections.routing_groups.as_deref() else {
        return kinds;
    };
    for group in &groups.groups {
        if let Ok(strategy) = RoutingStrategy::parse(&group.routing_strategy) {
            kinds.insert(strategy);
        }
    }
    kinds
}

// a sample cache the settings cannot open leaves the latency strategy reading an empty map, as a router without it does
fn latency_observations(config: &Config) -> Option<Arc<LatencyObservations>> {
    let settings = latency_settings(&config.sections.latency_observations);
    LatencyObservations::new(settings, wall_clock())
        .inspect_err(|error| tracing::error!(%error, "the latency sample cache cannot be built"))
        .ok()
        .map(Arc::new)
}

// LowestCostLoggingHandler's map lives in the router counters' minute windows, which every success callback writes
fn cost_router(caches: &RouterCaches) -> Arc<CostRouter<WindowCounters<RoutingStateStore>>> {
    let windows = WindowCounters {
        counters: Arc::clone(&caches.counters),
        values: Arc::clone(&caches.local),
    };
    Arc::new(CostRouter::new(windows, Arc::new(SystemTime::now)))
}

// BaseRoutingStrategy batches the v2 counters through their own sync loop over the router's tiers
fn usage_v2_accounting(
    config: &Config,
    caches: &RouterCaches,
    remote: Option<&Arc<RoutingStateStore>>,
) -> Arc<UsageV2Accounting<RoutingStateStore>> {
    let resolved = resolve(
        &config.sections.usage_v2_accounting,
        &config.sections.routing_state,
    );
    let counters = RouterCounters::new(
        resolved.counters,
        Arc::clone(&caches.local),
        remote.map(Arc::clone),
    );
    Arc::new(UsageV2Accounting {
        counters: Arc::new(counters),
        ttl: resolved.ttl,
    })
}

// LowestTPMLoggingHandler_v2.pre_call_check and async_pre_call_check over the accounting the v2 strategy reads
pub struct UsageV2PreCall {
    pub accounting: Arc<UsageV2Accounting<RoutingStateStore>>,
    pub clock: Clock,
}

#[async_trait]
impl DeploymentPreCallCheck for UsageV2PreCall {
    fn check(&self, deployment: &DeploymentSpec, _request: &JsonMap) -> Result<(), PreCallError> {
        let checked = self
            .accounting
            .pre_call_now(&facts(deployment), (self.clock)());
        refusal(deployment, checked)
    }

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        _request: &JsonMap,
    ) -> Result<(), PreCallError> {
        let checked = self
            .accounting
            .pre_call(&facts(deployment), (self.clock)())
            .await;
        refusal(deployment, checked)
    }
}

// model_info.id, litellm_params.model, and the rpm the deployment, its litellm_params or its model_info names
fn facts(deployment: &DeploymentSpec) -> DeploymentFacts<'_> {
    let model = match deployment.litellm_params.get("model") {
        Some(Json::Text(model)) => model.as_str(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            ""
        }
    };
    DeploymentFacts {
        model_id: deployment.id().unwrap_or_default(),
        model,
        limits: deployment_usage(deployment, &deployment.model_info),
        // a refusal reaches the caller as the deployment id and its 429, so the retries it would name go unread
        num_retries: None,
    }
}

// the rpm check raises litellm.RateLimitError, which the async check run cools the deployment for
fn refusal(
    deployment: &DeploymentSpec,
    checked: Result<(), RpmLimitExceeded>,
) -> Result<(), PreCallError> {
    checked.map_err(|_exceeded| PreCallError::RateLimited {
        deployment_id: deployment.id().unwrap_or_default().to_owned(),
        status: RpmLimitExceeded::STATUS_CODE,
    })
}
