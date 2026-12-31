use std::sync::{Arc, PoisonError};
use std::time::SystemTime;
use tokio::sync::OnceCell;

use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::WindowCounters;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::router_core::services::UsageV2;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::strategy_dispatch::selector::SelectorState;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::completion_ports::strategy_switch::SelectorChanges;

use super::{Phase, StrategyState};
use crate::routing::routing_value_store::wall_clock;

impl SelectorChanges for StrategyState {
    fn changed(&self, state: &SelectorState) {
        // Separate adapters may install the same service. Only writers coordinate with runtime startup.
        let phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        for selector in &state.callbacks {
            self.install(selector.strategy, *phase);
        }
    }
}

fn install_once<Service, Build>(cell: &OnceCell<Service>, build: Build)
where
    Build: FnOnce() -> Service,
{
    if cell.get().is_none() && cell.set(build()).is_err() {
        tracing::error!("concurrent strategy service installation");
    }
}

impl StrategyState {
    pub(super) fn install(&self, strategy: RoutingStrategy, phase: Phase) {
        match strategy {
            RoutingStrategy::LeastBusy => {
                if let Some(busy) = &self.busy {
                    install_once(&self.least_busy, || Arc::clone(busy));
                }
            }
            RoutingStrategy::LatencyBasedRouting => {
                install_once(&self.latency, || {
                    Arc::new(LatencyObservations {
                        settings: self.latency_settings,
                        store: Arc::clone(&self.caches.local),
                        clock: wall_clock(),
                    })
                });
            }
            RoutingStrategy::UsageBasedRouting => {
                install_once(&self.usage, || Arc::clone(&self.caches.local));
            }
            RoutingStrategy::UsageBasedRoutingV2 => self.install_usage_v2(phase),
            RoutingStrategy::CostBasedRouting => {
                install_once(&self.cost, || {
                    let windows = WindowCounters {
                        counters: Arc::clone(&self.caches.counters),
                        values: Arc::clone(&self.caches.local),
                    };
                    Arc::new(CostRouter::new(windows, Arc::new(SystemTime::now)))
                });
            }
            RoutingStrategy::SimpleShuffle
            | RoutingStrategy::Lar1
            | RoutingStrategy::ProviderBudgetRouting => {}
        }
    }

    fn install_usage_v2(&self, phase: Phase) {
        install_once(&self.usage_v2, || {
            let counters = Arc::new(RouterCounters::new(
                self.accounting.counters.clone(),
                Arc::clone(&self.caches.local),
                self.remote.clone(),
            ));
            if phase == Phase::Running {
                counters.start();
            }
            Arc::new(UsageV2 {
                ttl: self.accounting.ttl,
                counters,
            })
        });
    }

    pub(crate) fn start(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if *phase == Phase::Startup
            && let Some(service) = self.usage_v2.get()
        {
            service.counters.start();
        }
        *phase = Phase::Running;
    }
}
