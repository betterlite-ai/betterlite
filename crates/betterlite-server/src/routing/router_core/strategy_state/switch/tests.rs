#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;

use super::switch_loggers;
use crate::app::inference::router_completion::tests::startup::loaded_state;
use crate::routing::router_core::strategy_state::loggers::{
    LATENCY_NAME, LEAST_BUSY_NAME, SelectorLoggers,
};
use crate::routing::router_core::strategy_state::tests::{groups, names, strategy_config};

// a server whose routing groups built the least-busy and latency selectors, and no other
fn loggers() -> SelectorLoggers {
    let settings = groups(&["least-busy", "latency-based-routing"]);
    let config = strategy_config("simple-shuffle", &settings);
    let state = loaded_state(&config, &BTreeMap::new());
    let loggers = SelectorLoggers::of_server(&state);
    assert!(loggers.least_busy.is_some() && loggers.latency.is_some());
    assert!(loggers.usage.is_none() && loggers.usage_v2.is_none() && loggers.cost.is_none());
    loggers
}

fn kinds(strategies: &[RoutingStrategy]) -> BTreeSet<RoutingStrategy> {
    strategies.iter().copied().collect()
}

#[tokio::test]
async fn switch_loggers_to_latency_registers_its_selector_and_back_removes_it() {
    let loggers = loggers();
    let mut registry = CallbackRegistry::new(8);
    let shuffle = kinds(&[RoutingStrategy::SimpleShuffle]);
    let latency = kinds(&[RoutingStrategy::LatencyBasedRouting]);
    switch_loggers(&mut registry, &loggers, &shuffle, &latency);
    assert_eq!(names(&registry, CallbackList::Callbacks), [LATENCY_NAME]);
    assert!(names(&registry, CallbackList::Input).is_empty());
    switch_loggers(&mut registry, &loggers, &latency, &shuffle);
    assert!(names(&registry, CallbackList::Callbacks).is_empty());
}

#[tokio::test]
async fn switch_loggers_from_least_busy_leaves_the_input_list_too() {
    let loggers = loggers();
    let mut registry = CallbackRegistry::new(8);
    loggers.register(&mut registry);
    let both = kinds(&[
        RoutingStrategy::LeastBusy,
        RoutingStrategy::LatencyBasedRouting,
    ]);
    let latency = kinds(&[RoutingStrategy::LatencyBasedRouting]);
    switch_loggers(&mut registry, &loggers, &both, &latency);
    // a selector both sides use keeps its one entry
    assert_eq!(names(&registry, CallbackList::Callbacks), [LATENCY_NAME]);
    assert!(names(&registry, CallbackList::Input).is_empty());
    switch_loggers(&mut registry, &loggers, &latency, &both);
    assert_eq!(
        names(&registry, CallbackList::Callbacks),
        [LATENCY_NAME, LEAST_BUSY_NAME]
    );
    assert_eq!(names(&registry, CallbackList::Input), [LEAST_BUSY_NAME]);
}

#[tokio::test]
async fn switch_loggers_skip_a_selector_whose_service_was_never_built() {
    let loggers = loggers();
    let mut registry = CallbackRegistry::new(8);
    let shuffle = kinds(&[RoutingStrategy::SimpleShuffle]);
    let cost = kinds(&[RoutingStrategy::CostBasedRouting]);
    switch_loggers(&mut registry, &loggers, &shuffle, &cost);
    assert!(names(&registry, CallbackList::Callbacks).is_empty());
}
