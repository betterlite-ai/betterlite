use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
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
use chrono::DateTime;
use tokio::sync::OnceCell;

use self::loggers::least_busy::PendingWrites;
use self::loggers::selectors::registration_order;
use self::switch::LiveSelectors;
use super::rpm::Clock;
use crate::routing::latency_observations::latency_settings;
use crate::routing::usage_v2_accounting::resolve;

pub mod loggers;
pub mod switch;
mod tests;

// The selectors routing_strategy_init and _init_routing_groups build: one per strategy kind, since every selector keys Router.cache by model group
pub struct StrategyState {
    // Completion and single-call adapters over this runtime must see the same last applied settings.
    pub kept: Arc<Mutex<Option<KeptDispatch>>>,
    pub caches: RouterCaches,
    // Startup and replacement selectors must write to the same minute as the router's checks.
    pub clock: Clock,
    // the server's RoutingState holds the one in-flight store, which pass-through selection reads too
    pub least_busy: AtomicBool,
    // Both callback lists and later selector registrations use the same per-counter write order.
    pub in_flight_writes: Arc<PendingWrites>,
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
    // the live lists startup registered the selector loggers in, which a routing_strategy switch rewrites
    pub selector_loggers: OnceCell<Mutex<LiveSelectors>>,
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
        let kinds = registration_order(config);
        let usage_v2 = kinds
            .contains(&RoutingStrategy::UsageBasedRoutingV2)
            .then(|| usage_v2_accounting(config, caches, remote));
        let pre_call = usage_v2.as_ref().map(|accounting| {
            Arc::new(UsageV2PreCall {
                accounting: Arc::clone(accounting),
                clock: Arc::clone(&clock),
            })
        });
        Self {
            kept: Arc::new(Mutex::new(None)),
            caches: caches.clone(),
            least_busy: AtomicBool::new(kinds.contains(&RoutingStrategy::LeastBusy)),
            in_flight_writes: Arc::default(),
            latency: kinds
                .contains(&RoutingStrategy::LatencyBasedRouting)
                .then(|| {
                    let settings = latency_settings(&config.sections.latency_observations);
                    latency_observations(settings, Arc::clone(&clock))
                })
                .flatten(),
            switched_latency: OnceCell::new(),
            usage: AtomicBool::new(kinds.contains(&RoutingStrategy::UsageBasedRouting)),
            switched_usage_v2: OnceCell::new(),
            cost: OnceCell::new_with(
                kinds
                    .contains(&RoutingStrategy::CostBasedRouting)
                    .then(|| cost_router(caches, Arc::clone(&clock))),
            ),
            clock,
            usage_v2,
            pre_call,
            selector_loggers: OnceCell::new(),
        }
    }

    // The adapter outlives each selector. Snapshot the current check before starting any counter I/O.
    #[must_use]
    pub(crate) fn active_v2(&self) -> Option<Arc<UsageV2PreCall>> {
        let Some(live) = self.selector_loggers.get() else {
            return self.pre_call.as_ref().map(Arc::clone);
        };
        let current = live.lock().unwrap_or_else(PoisonError::into_inner);
        let logger = current.loggers.usage_v2.as_ref()?;
        Some(Arc::clone(&logger.check))
    }

    #[must_use]
    pub(crate) fn usage_v2_service(&self) -> Option<&UsageV2Accounting<RoutingStateStore>> {
        self.usage_v2
            .as_deref()
            .or_else(|| self.switched_usage_v2.get())
    }

    // The latency cache outlives a selector, including one created after startup.
    #[must_use]
    pub fn latency_service(&self) -> Option<&LatencyObservations> {
        self.latency
            .as_deref()
            .or_else(|| self.switched_latency.get().map(Arc::as_ref))
    }

    fn build_latency(&self, args: LatencyArgs) -> Option<Arc<LatencyObservations>> {
        let settings = Settings {
            ttl_seconds: args.ttl_seconds,
            lowest_latency_buffer: args.lowest_latency_buffer,
            max_latency_list_size: i64::from(args.max_latency_list_size),
            ttft_percentile: args.ttft_percentile,
        };
        if self.latency_service().is_none() {
            let service = latency_observations(settings, Arc::clone(&self.clock))?;
            if self.switched_latency.set(Arc::clone(&service)).is_ok() {
                return Some(service);
            }
        }
        let shared = self.latency_service()?;
        Some(Arc::new(shared.with_settings(settings)))
    }
}

// a sample cache the settings cannot open leaves the latency strategy reading an empty map, as a router without it does
fn latency_observations(settings: Settings, clock: Clock) -> Option<Arc<LatencyObservations>> {
    let seconds = Arc::new(move || {
        clock()
            .signed_duration_since(DateTime::UNIX_EPOCH)
            .as_seconds_f64()
    });
    LatencyObservations::new(settings, seconds)
        .inspect_err(|error| tracing::error!(%error, "the latency sample cache cannot be built"))
        .ok()
        .map(Arc::new)
}

// LowestCostLoggingHandler's map lives in the router counters' minute windows, which every success callback writes
fn cost_router(
    caches: &RouterCaches,
    clock: Clock,
) -> Arc<CostRouter<WindowCounters<RoutingStateStore>>> {
    let windows = WindowCounters {
        counters: Arc::clone(&caches.counters),
        values: Arc::clone(&caches.local),
    };
    Arc::new(CostRouter::new(
        windows,
        Arc::new(move || SystemTime::from(clock())),
    ))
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
impl DeploymentPreCallCheck for StrategyState {
    fn check(&self, deployment: &DeploymentSpec, _request: &JsonMap) -> Result<(), PreCallError> {
        reservation(self, deployment).map_or(Ok(()), |(active, facts)| {
            let checked = active.accounting.pre_call_now(&facts, (active.clock)());
            refusal(facts.model_id, checked)
        })
    }

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        _request: &JsonMap,
    ) -> Result<(), PreCallError> {
        let Some((active, facts)) = reservation(self, deployment) else {
            return Ok(());
        };
        let checked = active.accounting.pre_call(&facts, (active.clock)()).await;
        refusal(facts.model_id, checked)
    }
}

// model_info.id, litellm_params.model, and the rpm the deployment, its litellm_params or its model_info names
fn reservation<'deployment>(
    state: &StrategyState,
    deployment: &'deployment DeploymentSpec,
) -> Option<(Arc<UsageV2PreCall>, DeploymentFacts<'deployment>)> {
    let active = state.active_v2()?;
    let model = match deployment.litellm_params.get("model") {
        Some(Json::Text(model)) => model.as_str(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            ""
        }
    };
    let facts = DeploymentFacts {
        model_id: deployment.id().unwrap_or_default(),
        model,
        limits: deployment_usage(deployment, &deployment.model_info),
        // a refusal reaches the caller as the deployment id and its 429, so the retries it would name go unread
        num_retries: None,
    };
    Some((active, facts))
}

// the rpm check raises litellm.RateLimitError, which the async check run cools the deployment for
fn refusal(deployment_id: &str, checked: Result<(), RpmLimitExceeded>) -> Result<(), PreCallError> {
    checked.map_err(|_exceeded| PreCallError::RateLimited {
        deployment_id: deployment_id.to_owned(),
        status: RpmLimitExceeded::STATUS_CODE,
    })
}
