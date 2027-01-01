use std::collections::BTreeSet;

use betterlite_logging::registry::CallbackRegistry;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;

use super::loggers::{SelectorLoggers, lists};

mod tests;

// _unregister_router_selectors then _register_router_selector: a kind no selector uses any more leaves its lists, and a kind a new one uses joins them
pub fn switch_loggers(
    registry: &mut CallbackRegistry,
    loggers: &SelectorLoggers,
    retired: &BTreeSet<RoutingStrategy>,
    selected: &BTreeSet<RoutingStrategy>,
) {
    for kind in retired.difference(selected) {
        let Some((name, joined)) = lists(*kind) else {
            continue;
        };
        for list in joined {
            let removed = registry.remove_class_from_list(name, *list);
            tracing::debug!(removed, callback = name, "retired router selector callback");
        }
    }
    // the services outlive a switch, so a selector that returns reads what the cache still holds
    for kind in selected.difference(retired) {
        loggers.register_kind(registry, *kind);
    }
}
