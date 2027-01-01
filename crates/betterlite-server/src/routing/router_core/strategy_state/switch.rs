use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::Duration;

use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::settings::Settings;
use betterlite_router::router_core::services::SelectorChanges;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs, UsageArgs};
use betterlite_router::strategy_dispatch::selector::{Selector, SelectorId, SelectorState};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_v2_accounting::UsageV2Accounting;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use super::loggers::cost::CostLogger;
use super::loggers::latency::LatencyLogger;
use super::loggers::least_busy::LeastBusyLogger;
use super::loggers::usage::{UsageLogger, UsageV2Logger};
use super::loggers::{SelectorLoggers, lists};
use super::{StrategyState, UsageV2PreCall, cost_router, latency_observations};
use crate::routing::io_token_limits::Runtime;
use crate::routing::router_core::rpm::Clock;
use crate::routing::router_core::rpm::windows::CacheWindows;
use crate::state::ServerState;

mod tests;

// The registry owns loggers that can hold the router. A switch must not keep the registry alive.
pub struct LiveSelectors {
    registry: Weak<RwLock<CallbackRegistry>>,
    loggers: SelectorLoggers,
    // Startup knows the kinds in config order. The first dispatch notification supplies their identities.
    listed: Option<Vec<Selector>>,
    in_flight: Option<Arc<LeastBusyLogger>>,
    windows: Arc<CacheWindows>,
    clock: Clock,
    counters: Arc<RouterCounters<RoutingStateStore>>,
    tracker: TaskTracker,
}

// _build_strategy_selector over Router.cache: the first registered selector of a kind builds its service, and later ones share it
impl SelectorChanges for StrategyState {
    fn changed(&self, state: &SelectorState) {
        for selector in &state.callbacks {
            activate(self, selector);
        }
        let latency = state.callbacks.iter().find_map(|selector| {
            let SelectorArgs::Latency(arguments) = selector.args else {
                return None;
            };
            self.build_latency(arguments)
        });
        let Some(live) = self.selector_loggers.get() else {
            return;
        };
        let mut active = live.lock().unwrap_or_else(PoisonError::into_inner);
        active.switch(self, state, latency.as_ref());
    }
}

fn activate(state: &StrategyState, selector: &Selector) {
    match selector.strategy {
        RoutingStrategy::LeastBusy => state.least_busy.store(true, Ordering::Relaxed),
        RoutingStrategy::UsageBasedRouting => state.usage.store(true, Ordering::Relaxed),
        RoutingStrategy::UsageBasedRoutingV2 => {
            if let SelectorArgs::Usage(arguments) = selector.args {
                build_usage_v2(state, arguments);
            }
        }
        RoutingStrategy::CostBasedRouting => {
            if state.cost.initialized() {
                return;
            }
            let router = cost_router(&state.caches, Arc::clone(&state.clock));
            if state.cost.set(router).is_err() {
                tracing::debug!("another selector initialized cost routing");
            }
        }
        RoutingStrategy::LatencyBasedRouting
        | RoutingStrategy::SimpleShuffle
        | RoutingStrategy::Lar1
        | RoutingStrategy::ProviderBudgetRouting => {}
    }
}

// The runtime already starts and drains these counters, including when v2 was absent at startup.
fn build_usage_v2(state: &StrategyState, args: UsageArgs) {
    if state.usage_v2.is_some() || state.switched_usage_v2.initialized() {
        return;
    }
    let accounting = UsageV2Accounting {
        counters: Arc::clone(&state.caches.counters),
        ttl: Duration::from_secs(u64::try_from(args.ttl_seconds).unwrap_or_default()),
    };
    if state.switched_usage_v2.set(accounting).is_err() {
        tracing::debug!("another selector initialized v2 usage routing");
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

impl LiveSelectors {
    pub(crate) fn attach(state: &ServerState, runtime: &Runtime, loggers: SelectorLoggers) {
        let live = Self {
            registry: Arc::downgrade(&state.shared.callbacks),
            loggers,
            listed: None,
            in_flight: LeastBusyLogger::of_server(state),
            clock: Arc::clone(&runtime.strategies.clock),
            windows: Arc::new(CacheWindows {
                cache: Arc::clone(&state.shared.cache),
            }),
            counters: Arc::clone(&runtime.counters),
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
    fn switch(
        &mut self,
        strategies: &StrategyState,
        state: &SelectorState,
        latency: Option<&Arc<LatencyObservations>>,
    ) {
        let Some(shared) = self.registry.upgrade() else {
            return;
        };
        let mut kept = BTreeSet::new();
        let mut registry = shared.write().unwrap_or_else(PoisonError::into_inner);
        for &kind in &self.loggers.order {
            if self.retained(kind, state) {
                kept.insert(kind);
            } else {
                retire(&mut registry, kind);
            }
        }
        self.loggers.order.retain(|kind| kept.contains(kind));
        for selector in &state.callbacks {
            if kept.insert(selector.strategy) {
                self.prepare(strategies, selector, latency);
                self.loggers.register_kind(&mut registry, selector.strategy);
                self.loggers.order.push(selector.strategy);
            }
        }
        drop(registry);
        self.listed = Some(state.callbacks.clone());
    }

    fn retained(&self, kind: RoutingStrategy, state: &SelectorState) -> bool {
        state.callbacks.iter().any(|selector| {
            if selector.strategy != kind {
                return false;
            }
            if let Some(previous) = &self.listed {
                return previous.contains(selector);
            }
            // The dispatch allocates its startup default first. A replacement gets a new identity
            // even when an argument-only change is the first notification the server receives.
            state.selector.as_ref() != Some(selector) || selector.id == SelectorId(0)
        })
    }

    // Only selectors announced by the dispatch get a logger. The cost logger writes the router the routes read.
    fn prepare(
        &mut self,
        strategies: &StrategyState,
        selector: &Selector,
        latency: Option<&Arc<LatencyObservations>>,
    ) {
        match selector.strategy {
            RoutingStrategy::LeastBusy => {
                self.loggers.least_busy.clone_from(&self.in_flight);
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
                self.loggers.cost = strategies.cost.get().map(|router| {
                    Arc::new(CostLogger {
                        router: Arc::clone(router),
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
                clock: Arc::clone(&self.clock),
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
                clock: Arc::clone(&self.clock),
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
