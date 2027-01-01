pub mod cost;
pub mod latency;
pub mod least_busy;
pub mod selectors;
mod tests;
pub mod usage;

use std::sync::Arc;

use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::strategy_dispatch::args::UsageArgs;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use chrono::Utc;
use indexmap::IndexMap;

use self::cost::CostLogger;
use self::latency::LatencyLogger;
use self::least_busy::LeastBusyLogger;
use self::selectors::{registration_order, usage_ttl};
use self::usage::{UsageLogger, UsageV2Logger};
use crate::routing::router_core::rpm::windows::CacheWindows;
use crate::state::ServerState;

pub const LEAST_BUSY_NAME: &str = "LeastBusyLoggingHandler";
pub const LATENCY_NAME: &str = "LowestLatencyLoggingHandler";
pub const USAGE_NAME: &str = "LowestTPMLoggingHandler";
pub const USAGE_V2_NAME: &str = "LowestTPMLoggingHandler_v2";
pub const COST_NAME: &str = "LowestCostLoggingHandler";

// _register_router_selector: least-busy joins litellm.input_callback for log_pre_api_call, and every selector litellm.callbacks
const INPUT_AND_CALLBACKS: &[CallbackList] = &[CallbackList::Input, CallbackList::Callbacks];
const CALLBACKS: &[CallbackList] = &[CallbackList::Callbacks];

// one logger per selector state StrategyState built, so a strategy nobody configured writes nothing
#[derive(Default)]
pub struct SelectorLoggers {
    pub least_busy: Option<Arc<LeastBusyLogger>>,
    pub latency: Option<Arc<LatencyLogger>>,
    pub usage: Option<Arc<UsageLogger>>,
    pub usage_v2: Option<Arc<UsageV2Logger>>,
    pub cost: Option<Arc<CostLogger>>,
    // the configured strategy, then each routing group's in config order, as Router.__init__ registers them
    pub order: Vec<RoutingStrategy>,
}

impl SelectorLoggers {
    // the selectors' state lives on the routing Runtime and the in-flight counts on the server's RoutingState
    #[must_use]
    pub fn of_server(state: &ServerState) -> Self {
        let Some(runtime) = state.token_limits.as_ref() else {
            return Self::default();
        };
        let strategies = &runtime.strategies;
        let tracker = state.shared.http.tracker.clone();
        let in_flight = state.routing.services().least_busy();
        Self {
            least_busy: in_flight
                .filter(|_service| strategies.least_busy)
                .map(|service| {
                    Arc::new(LeastBusyLogger {
                        service,
                        tracker: tracker.clone(),
                    })
                }),
            latency: strategies.latency.as_ref().map(|observations| {
                Arc::new(LatencyLogger {
                    observations: Arc::clone(observations),
                })
            }),
            usage: strategies.usage.then(|| {
                Arc::new(UsageLogger {
                    windows: Arc::new(CacheWindows {
                        cache: Arc::clone(&state.shared.cache),
                    }),
                    // chat setup refused an unreadable ttl before the server started
                    ttl_seconds: usage_ttl(&state.config, &state.shared.environment)
                        .unwrap_or_else(|error| {
                            tracing::error!(%error, "the usage selector keeps the one minute ttl");
                            UsageArgs::default().ttl_seconds
                        }),
                    clock: Arc::new(Utc::now),
                })
            }),
            usage_v2: strategies.pre_call.as_ref().map(|check| {
                Arc::new(UsageV2Logger {
                    check: Arc::clone(check),
                })
            }),
            cost: strategies.cost.as_ref().map(|router| {
                Arc::new(CostLogger {
                    router: Arc::clone(router),
                    tracker,
                })
            }),
            order: registration_order(&state.config),
        }
    }

    // Router.__init__ registers the default selector first, then each routing group's, before deployment_callback_on_success and the budget limiter
    pub fn register(&self, registry: &mut CallbackRegistry) {
        for kind in &self.order {
            self.register_kind(registry, *kind);
        }
    }

    // a kind whose service was never built has no logger to register
    pub fn register_kind(&self, registry: &mut CallbackRegistry, kind: RoutingStrategy) {
        let Some(logger) = self.logger(kind) else {
            return;
        };
        let Some((name, lists)) = lists(kind) else {
            return;
        };
        for list in lists {
            let identity = CallbackIdentity {
                class_name: name.to_owned(),
                attributes: IndexMap::new(),
            };
            let sink = CallbackSink::Logger(Arc::clone(&logger));
            let registration = registry.register(identity, sink, *list);
            tracing::debug!(
                ?registration,
                callback = name,
                "router selector callback registration"
            );
        }
    }

    fn logger(&self, kind: RoutingStrategy) -> Option<Arc<dyn CallbackLogger>> {
        match kind {
            RoutingStrategy::LeastBusy => self
                .least_busy
                .as_ref()
                .map(|logger| -> Arc<dyn CallbackLogger> { Arc::<LeastBusyLogger>::clone(logger) }),
            RoutingStrategy::LatencyBasedRouting => self
                .latency
                .as_ref()
                .map(|logger| -> Arc<dyn CallbackLogger> { Arc::<LatencyLogger>::clone(logger) }),
            RoutingStrategy::UsageBasedRouting => self
                .usage
                .as_ref()
                .map(|logger| -> Arc<dyn CallbackLogger> { Arc::<UsageLogger>::clone(logger) }),
            RoutingStrategy::UsageBasedRoutingV2 => self
                .usage_v2
                .as_ref()
                .map(|logger| -> Arc<dyn CallbackLogger> { Arc::<UsageV2Logger>::clone(logger) }),
            RoutingStrategy::CostBasedRouting => self
                .cost
                .as_ref()
                .map(|logger| -> Arc<dyn CallbackLogger> { Arc::<CostLogger>::clone(logger) }),
            RoutingStrategy::SimpleShuffle
            | RoutingStrategy::Lar1
            | RoutingStrategy::ProviderBudgetRouting => None,
        }
    }
}

// the class name a kind's selector registers under and the lists it joins; simple-shuffle, lar1 and provider budgets build no selector
#[must_use]
pub const fn lists(kind: RoutingStrategy) -> Option<(&'static str, &'static [CallbackList])> {
    match kind {
        RoutingStrategy::LeastBusy => Some((LEAST_BUSY_NAME, INPUT_AND_CALLBACKS)),
        RoutingStrategy::LatencyBasedRouting => Some((LATENCY_NAME, CALLBACKS)),
        RoutingStrategy::UsageBasedRouting => Some((USAGE_NAME, CALLBACKS)),
        RoutingStrategy::UsageBasedRoutingV2 => Some((USAGE_V2_NAME, CALLBACKS)),
        RoutingStrategy::CostBasedRouting => Some((COST_NAME, CALLBACKS)),
        RoutingStrategy::SimpleShuffle
        | RoutingStrategy::Lar1
        | RoutingStrategy::ProviderBudgetRouting => None,
    }
}

// kwargs["litellm_params"]["metadata"]["model_group"], which the router's target stamps on every routed call
#[must_use]
pub fn model_group(event: &LoggerEvent) -> Option<&str> {
    match event.litellm_metadata.get("model_group") {
        Some(Json::Text(group)) => Some(group.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// the two litellm_params keys the usage selector reads: the logged metadata and model_info.id
#[must_use]
pub fn litellm_params(event: &LoggerEvent) -> JsonMap {
    let mut params = JsonMap::new();
    params.insert(
        "metadata".to_owned(),
        Json::Object((*event.litellm_metadata).clone()),
    );
    // the router copies model_info into the metadata, so a payload that excludes model_id still names the deployment
    if let Some(id) = model_info_id(&event.litellm_metadata).or(event.payload.model_id.as_deref()) {
        let model_info = IndexMap::from([("id".to_owned(), Json::Text(id.to_owned()))]);
        params.insert("model_info".to_owned(), Json::Object(model_info));
    }
    params
}

// isinstance(response_obj, ModelResponse): only a chat reply carries the usage the latency and cost selectors count
pub const CHAT_CALL_TYPES: [&str; 2] = ["completion", "acompletion"];
