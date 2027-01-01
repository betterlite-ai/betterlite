use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_logging::registry::CallbackRegistry;
use betterlite_router::router_core::services::SelectorChanges;
use betterlite_router::strategy_dispatch::selector::{Selector, SelectorId, SelectorState};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;

use super::StrategyState;
use super::loggers::{SelectorLoggers, lists};

mod tests;

// the live litellm.callbacks and litellm.input_callback a running server's selectors sit in, and the selectors a switch last listed there
pub struct LiveSelectors {
    pub registry: Arc<RwLock<CallbackRegistry>>,
    pub loggers: SelectorLoggers,
    // None until the first switch, while the lists hold what startup registered in loggers.order
    pub listed: Mutex<Option<Vec<Selector>>>,
}

// the seam a routing_strategy switch reports its dispatch's selectors to, once startup handed over the live lists
impl SelectorChanges for StrategyState {
    fn changed(&self, state: &SelectorState) {
        let Some(live) = self.selector_loggers.get() else {
            tracing::debug!(
                "a routing strategy switch arrived before the selector loggers registered"
            );
            return;
        };
        live.switch(&state.callbacks);
    }
}

impl LiveSelectors {
    // _unregister_router_selectors drops each retired selector by identity, and _register_router_selector appends each new one, an args-only rebuild too
    pub fn switch(&self, current: &[Selector]) {
        let mut listed = self.listed.lock().unwrap_or_else(PoisonError::into_inner);
        let (retired, joining) = match listed.as_deref() {
            None => {
                let started: BTreeSet<RoutingStrategy> =
                    self.loggers.order.iter().copied().collect();
                let kinds: BTreeSet<RoutingStrategy> =
                    current.iter().map(|selector| selector.strategy).collect();
                // startup built a logger only for the kinds it listed, so a first switch can only drop some
                (started.difference(&kinds).copied().collect(), Vec::new())
            }
            Some(before) => rebuilt(before, current),
        };
        let mut registry = self
            .registry
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for kind in &retired {
            let Some((name, joined)) = lists(*kind) else {
                continue;
            };
            for list in joined {
                let removed = registry.remove_class_from_list(name, *list);
                tracing::debug!(removed, callback = name, "retired router selector callback");
            }
        }
        // the services outlive a switch, so a selector that returns reads what the cache still holds
        for kind in joining {
            self.loggers.register_kind(&mut registry, kind);
        }
        drop(registry);
        *listed = Some(current.to_vec());
    }
}

// the kinds whose listed selector left, and in list order each kind a new selector brings or a kept one must list again
fn rebuilt(
    before: &[Selector],
    current: &[Selector],
) -> (BTreeSet<RoutingStrategy>, Vec<RoutingStrategy>) {
    let kept: BTreeSet<SelectorId> = current.iter().map(|selector| selector.id).collect();
    let listed: BTreeSet<SelectorId> = before.iter().map(|selector| selector.id).collect();
    let retired: BTreeSet<RoutingStrategy> = before
        .iter()
        .filter(|selector| !kept.contains(&selector.id))
        .map(|selector| selector.strategy)
        .collect();
    let joining = current
        .iter()
        .filter(|selector| !listed.contains(&selector.id) || retired.contains(&selector.strategy))
        .map(|selector| selector.strategy)
        .collect();
    (retired, joining)
}
