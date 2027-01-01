use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::Duration;

use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::settings::Settings;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::router_core::services::{RouteServices as _, SelectorChanges};
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::RoutingValueStore;
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs};
use betterlite_router::strategy_dispatch::selector::{Selector, SelectorState};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_v2_accounting::UsageV2Accounting;
use chrono::Utc;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use super::loggers::cost::CostLogger;
use super::loggers::latency::LatencyLogger;
use super::loggers::least_busy::LeastBusyLogger;
use super::loggers::usage::{UsageLogger, UsageV2Logger};
use super::loggers::{SelectorLoggers, lists};
use super::{StrategyState, UsageV2PreCall, cost_router};
use crate::routing::io_token_limits::Runtime;
use crate::routing::router_core::rpm::windows::CacheWindows;
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;

mod tests;

// The registry owns loggers that can hold the router. A switch must not keep the registry alive.
pub struct LiveSelectors {
    registry: Weak<RwLock<CallbackRegistry>>,
    loggers: SelectorLoggers,
    // Startup knows the kinds in config order. The first dispatch notification supplies their identities.
    listed: Option<Vec<Selector>>,
    in_flight: Option<Arc<LeastBusy>>,
    windows: Arc<CacheWindows>,
    counters: Arc<RouterCounters<RoutingStateStore>>,
    local: Arc<RoutingValueStore>,
    tracker: TaskTracker,
}

impl SelectorChanges for StrategyState {
    fn changed(&self, state: &SelectorState) {
        for selector in &state.callbacks {
            if let SelectorArgs::Latency(arguments) = selector.args {
                self.build_latency(arguments);
            }
        }
        let Some(live) = self.selector_loggers.get() else {
            return;
        };
        let mut active = live.lock().unwrap_or_else(PoisonError::into_inner);
        let latency = self
            .latency
            .as_ref()
            .or_else(|| self.switched_latency.get());
        active.switch(&state.callbacks, latency);
    }
}

impl StrategyState {
    // The latency cache outlives a selector, including one created after startup.
    #[must_use]
    pub fn latency_service(&self) -> Option<&LatencyObservations> {
        self.latency
            .as_deref()
            .or_else(|| self.switched_latency.get().map(Arc::as_ref))
    }

    fn build_latency(&self, args: LatencyArgs) {
        if self.latency_service().is_some() {
            return;
        }
        let settings = Settings {
            ttl_seconds: args.ttl_seconds,
            lowest_latency_buffer: args.lowest_latency_buffer,
            max_latency_list_size: i64::from(args.max_latency_list_size),
            ttft_percentile: args.ttft_percentile,
        };
        match LatencyObservations::new(settings, wall_clock()) {
            Ok(service) => {
                if self.switched_latency.set(Arc::new(service)).is_err() {
                    tracing::debug!("another selection installed the latency cache");
                }
            }
            Err(error) => tracing::error!(%error, "the latency sample cache cannot be built"),
        }
    }
}

impl LiveSelectors {
    pub(crate) fn attach(state: &ServerState, runtime: &Runtime, loggers: SelectorLoggers) {
        let live = Self {
            registry: Arc::downgrade(&state.shared.callbacks),
            loggers,
            listed: None,
            in_flight: state.routing.services().least_busy(),
            windows: Arc::new(CacheWindows {
                cache: Arc::clone(&state.shared.cache),
            }),
            counters: Arc::clone(&runtime.counters),
            local: Arc::clone(&runtime.local),
            tracker: state.shared.http.tracker.clone(),
        };
        if runtime
            .strategies
            .selector_loggers
            .set(Mutex::new(live))
            .is_err()
        {
            tracing::debug!("the routing strategy switch already holds the selector loggers");
        }
    }

    // One callback per kind. Keep its position while any selector sharing it remains registered.
    fn switch(&mut self, current: &[Selector], latency: Option<&Arc<LatencyObservations>>) {
        let Some(shared) = self.registry.upgrade() else {
            return;
        };
        let mut kept = BTreeSet::new();
        let mut registry = shared.write().unwrap_or_else(PoisonError::into_inner);
        for &kind in &self.loggers.order {
            if self.retained(kind, current) {
                kept.insert(kind);
            } else {
                retire(&mut registry, kind);
            }
        }
        self.loggers.order.retain(|kind| kept.contains(kind));
        for selector in current {
            if kept.insert(selector.strategy) {
                self.prepare(selector, latency);
                self.loggers.register_kind(&mut registry, selector.strategy);
                self.loggers.order.push(selector.strategy);
            }
        }
        drop(registry);
        self.listed = Some(current.to_vec());
    }

    fn retained(&self, kind: RoutingStrategy, current: &[Selector]) -> bool {
        current.iter().any(|selector| {
            if selector.strategy != kind {
                return false;
            }
            if let Some(previous) = &self.listed {
                return previous.contains(selector);
            }
            let SelectorArgs::Usage(args) = selector.args else {
                return true;
            };
            if kind == RoutingStrategy::UsageBasedRouting {
                return self
                    .loggers
                    .usage
                    .as_ref()
                    .is_some_and(|logger| logger.ttl_seconds == args.ttl_seconds);
            }
            self.loggers.usage_v2.as_ref().is_some_and(|logger| {
                i64::try_from(logger.check.accounting.ttl.as_secs()) == Ok(args.ttl_seconds)
            })
        })
    }

    // Only selectors announced by the dispatch get a logger. Reuse the runtime's stores across retirements.
    fn prepare(&mut self, selector: &Selector, latency: Option<&Arc<LatencyObservations>>) {
        match selector.strategy {
            RoutingStrategy::LeastBusy => {
                self.loggers.least_busy = self.in_flight.as_ref().map(|service| {
                    Arc::new(LeastBusyLogger {
                        service: Arc::clone(service),
                        tracker: self.tracker.clone(),
                    })
                });
            }
            RoutingStrategy::LatencyBasedRouting => {
                self.loggers.latency = latency.map(|observations| {
                    Arc::new(LatencyLogger {
                        observations: Arc::clone(observations),
                    })
                });
            }
            RoutingStrategy::UsageBasedRouting | RoutingStrategy::UsageBasedRoutingV2 => {
                if let SelectorArgs::Usage(args) = selector.args {
                    self.prepare_usage(selector.strategy, args.ttl_seconds);
                }
            }
            RoutingStrategy::CostBasedRouting => {
                self.loggers.cost.get_or_insert_with(|| {
                    Arc::new(CostLogger {
                        router: cost_router(&self.counters, &self.local),
                        tracker: self.tracker.clone(),
                    })
                });
            }
            RoutingStrategy::SimpleShuffle
            | RoutingStrategy::Lar1
            | RoutingStrategy::ProviderBudgetRouting => {}
        }
    }

    fn prepare_usage(&mut self, kind: RoutingStrategy, ttl_seconds: i64) {
        if kind == RoutingStrategy::UsageBasedRouting {
            self.loggers.usage = Some(Arc::new(UsageLogger {
                windows: Arc::<CacheWindows>::clone(&self.windows),
                ttl_seconds,
                clock: Arc::new(Utc::now),
            }));
            return;
        }
        // An existing v2 selector has its own sync loop. Otherwise use the runtime's running counters.
        let counters = self
            .loggers
            .usage_v2
            .as_ref()
            .map_or(&self.counters, |logger| &logger.check.accounting.counters);
        let accounting = UsageV2Accounting {
            counters: Arc::clone(counters),
            ttl: Duration::from_secs(u64::try_from(ttl_seconds).unwrap_or_default()),
        };
        self.loggers.usage_v2 = Some(Arc::new(UsageV2Logger {
            check: Arc::new(UsageV2PreCall {
                accounting: Arc::new(accounting),
                clock: Arc::new(Utc::now),
            }),
        }));
    }
}

fn retire(registry: &mut CallbackRegistry, kind: RoutingStrategy) {
    let Some((name, joined)) = lists(kind) else {
        return;
    };
    let identity = CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    };
    for list in joined {
        let removed = registry.remove_from_list(&identity, *list);
        tracing::debug!(removed, callback = name, "retired router selector callback");
    }
}
