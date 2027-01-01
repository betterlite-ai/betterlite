#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::settings::Settings;
use betterlite_router::router_core::services::{RouteServices, SelectorChanges, StrategySwitch};
use betterlite_router::router_runtime_settings::applied::{AppliedSettings, AppliedStrategy};
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs};
use betterlite_router::strategy_dispatch::groups::GroupStrategy;
use betterlite_router::strategy_dispatch::selector::SelectorState;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::Selection;

use super::settle;
use crate::completion_ports::routing::eligibility::SyncRouteServices;
use crate::completion_ports::routing::{RoutingAdapter, RoutingConfig};
use crate::completion_ports::tests::support::{
    Cooldowns, chat_request, lock, routing_config, two_deployments,
};
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;

#[derive(Default)]
struct Recorded(Mutex<Vec<SelectorState>>);

impl SelectorChanges for Recorded {
    fn changed(&self, state: &SelectorState) {
        lock(&self.0).push(state.clone());
    }
}

struct Switching(StrategySwitch);

impl RouteServices for Switching {
    fn strategy_switch(&self) -> Option<&StrategySwitch> {
        Some(&self.0)
    }
}

fn switching() -> (RoutingConfig, Arc<Recorded>) {
    let recorded = Arc::new(Recorded::default());
    let changes = Arc::<Recorded>::clone(&recorded);
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.services = Arc::new(Switching(StrategySwitch {
        kept: Arc::new(Mutex::new(None)),
        changes,
    }));
    (config, recorded)
}

fn applied(router: &ProxyRouter, strategy: RoutingStrategy, args: Option<SelectorArgs>) {
    let settings = AppliedSettings {
        model_group_alias: None,
        enable_weighted_failover: None,
        enable_tag_filtering: None,
        tag_routing_prefix: None,
        allowed_fails: None,
        cooldown_time: None,
        num_retries: None,
        timeout: None,
        retry_after: None,
        retry_policy: None,
        model_group_retry_policy: None,
        fallbacks: None,
        context_window_fallbacks: None,
        optional_pre_call_checks: None,
        strategy: Some(AppliedStrategy { strategy, args }),
    };
    *router
        .applied
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(settings);
}

fn latency(buffer: f64, ttft_percentile: Option<f64>) -> SelectorArgs {
    SelectorArgs::Latency(LatencyArgs {
        ttl_seconds: 3600.0_f64,
        lowest_latency_buffer: buffer,
        max_latency_list_size: 10_u32,
        ttft_percentile,
    })
}

fn grouped(router: &ProxyRouter, strategy: RoutingStrategy) {
    let group = RoutingGroup {
        group_name: String::from("grouped"),
        models: vec![String::from("chat")],
        routing_strategy: GroupStrategy::Routing(strategy),
        routing_strategy_args: None,
        model_priorities: None,
    };
    let known = BTreeSet::from([String::from("chat")]);
    let built = RoutingGroupIndex::build(vec![group], &known, &BTreeMap::new()).unwrap();
    let mut indexes = RouterIndexes::clone(&router.indexes_snapshot());
    indexes.routing_groups = built.index;
    *router
        .indexes
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(indexes);
}

fn strategies(state: &SelectorState) -> Vec<RoutingStrategy> {
    state
        .callbacks
        .iter()
        .map(|selector| selector.strategy)
        .collect()
}

fn changes(recorded: &Recorded) -> Vec<SelectorState> {
    lock(&recorded.0).clone()
}

#[tokio::test]
async fn strategy_switch_reinits_the_adapter_dispatch_once_across_two_calls() {
    let router = two_deployments();
    let (config, recorded) = switching();
    let adapter = RoutingAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(config),
    };
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.0_f64, None)),
    );
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    adapter.select(&selection).await.unwrap();
    adapter.select(&selection).await.unwrap();
    let seen = changes(&recorded);
    assert_eq!(seen.len(), 1);
    let selector = seen[0].selector.unwrap();
    assert_eq!(selector.strategy, RoutingStrategy::LatencyBasedRouting);
    assert_eq!(
        strategies(&seen[0]),
        vec![RoutingStrategy::LatencyBasedRouting]
    );
}

#[test]
fn strategy_switch_args_alone_rebuild_the_default_selector_and_keep_it_for_invalid_args() {
    let router = two_deployments();
    grouped(&router, RoutingStrategy::LeastBusy);
    let (config, recorded) = switching();
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.0_f64, None)),
    );
    settle(&config, &router).unwrap();
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.5_f64, None)),
    );
    let rebuilt = settle(&config, &router).unwrap();
    assert_eq!(rebuilt.routing.args, Some(latency(0.5_f64, None)));
    let seen = changes(&recorded);
    assert_eq!(seen.len(), 2);
    let (first, second) = (seen[0].selector.unwrap(), seen[1].selector.unwrap());
    assert_ne!(first.id, second.id);
    assert_eq!(second.args, latency(0.5_f64, None));
    // the args path leaves the group selectors registered as they were
    let group_selector = |state: &SelectorState| {
        state
            .callbacks
            .iter()
            .find(|selector| selector.strategy == RoutingStrategy::LeastBusy)
            .map(|selector| selector.id)
    };
    assert_eq!(group_selector(&seen[0]), group_selector(&seen[1]));
    assert!(!seen[1].callbacks.contains(&first));
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.5_f64, Some(1.5_f64))),
    );
    let kept = settle(&config, &router).unwrap();
    assert_eq!(kept.routing.args, Some(latency(0.5_f64, None)));
    assert_eq!(changes(&recorded).len(), 2);
}

#[test]
fn strategy_switch_new_routing_groups_rebuild_only_the_group_selectors() {
    let router = two_deployments();
    let (config, recorded) = switching();
    settle(&config, &router).unwrap();
    assert!(changes(&recorded).is_empty());
    grouped(&router, RoutingStrategy::LeastBusy);
    settle(&config, &router).unwrap();
    grouped(&router, RoutingStrategy::LatencyBasedRouting);
    let settled = settle(&config, &router).unwrap();
    assert_eq!(settled.routing.strategy, RoutingStrategy::SimpleShuffle);
    let seen = changes(&recorded);
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].selector, None);
    assert_eq!(strategies(&seen[0]), vec![RoutingStrategy::LeastBusy]);
    assert_eq!(
        strategies(&seen[1]),
        vec![RoutingStrategy::LatencyBasedRouting]
    );
    // the same groups in a new Arc change nothing
    grouped(&router, RoutingStrategy::LatencyBasedRouting);
    settle(&config, &router).unwrap();
    assert_eq!(changes(&recorded).len(), 2);
}

#[test]
fn strategy_switch_alias_changes_do_not_replace_group_selectors() {
    let router = two_deployments();
    grouped(&router, RoutingStrategy::LeastBusy);
    let (config, recorded) = switching();
    let before = settle(&config, &router).unwrap();
    let mut indexes = RouterIndexes::clone(&before.indexes);
    indexes.routing_groups.replace_aliases(
        &BTreeSet::from(["chat".to_owned()]),
        BTreeMap::from([("grouped".to_owned(), "chat".to_owned())]),
    );
    *router.indexes.write().unwrap() = Arc::new(indexes);
    let after = settle(&config, &router).unwrap();
    assert!(
        before
            .indexes
            .routing_groups
            .callable_group("grouped")
            .is_some()
    );
    assert!(
        after
            .indexes
            .routing_groups
            .callable_group("grouped")
            .is_none()
    );
    assert!(Arc::ptr_eq(&after.indexes, &router.indexes_snapshot()));
    assert_eq!(changes(&recorded).len(), 1);
}

#[test]
fn strategy_switch_a_new_strategy_rebuilds_the_group_selectors_too() {
    let router = two_deployments();
    grouped(&router, RoutingStrategy::LeastBusy);
    let (config, recorded) = switching();
    settle(&config, &router).unwrap();
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.0_f64, None)),
    );
    settle(&config, &router).unwrap();
    let seen = changes(&recorded);
    assert_eq!(seen.len(), 2);
    let group_ids = |state: &SelectorState| {
        state
            .callbacks
            .iter()
            .filter(|selector| selector.strategy == RoutingStrategy::LeastBusy)
            .map(|selector| selector.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(group_ids(&seen[0]).len(), 1);
    assert_eq!(group_ids(&seen[1]).len(), 1);
    assert_ne!(group_ids(&seen[0]), group_ids(&seen[1]));
}

#[test]
fn strategy_switch_a_rebuilt_router_with_the_same_applied_values_triggers_nothing() {
    let router = two_deployments();
    let (config, recorded) = switching();
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.0_f64, None)),
    );
    settle(&config, &router).unwrap();
    let rebuilt = two_deployments();
    applied(
        &rebuilt,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.0_f64, None)),
    );
    let settled = settle(&config, &rebuilt).unwrap();
    // a rebuilt router reads no applied value until the sync publishes again, and keeps the strategy
    let unpublished = settle(&config, &two_deployments()).unwrap();
    assert_eq!(changes(&recorded).len(), 1);
    let expected = AppliedStrategy {
        strategy: RoutingStrategy::LatencyBasedRouting,
        args: Some(latency(0.0_f64, None)),
    };
    assert_eq!(settled.routing, expected);
    assert_eq!(unpublished.routing, expected);
}

#[test]
fn strategy_switch_two_concurrent_calls_apply_one_change_once() {
    let router = two_deployments();
    let (config, recorded) = switching();
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.0_f64, None)),
    );
    thread::scope(|scope| {
        let first = scope.spawn(|| settle(&config, &router).unwrap());
        let second = scope.spawn(|| settle(&config, &router).unwrap());
        assert_eq!(
            first.join().unwrap().routing,
            second.join().unwrap().routing
        );
    });
    assert_eq!(changes(&recorded).len(), 1);
}

#[test]
fn strategy_switch_an_init_that_fails_keeps_the_previous_strategy() {
    let router = two_deployments();
    let (config, recorded) = switching();
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.0_f64, Some(0.0_f64))),
    );
    let settled = settle(&config, &router).unwrap();
    assert_eq!(settled.routing.strategy, RoutingStrategy::SimpleShuffle);
    assert!(changes(&recorded).is_empty());
}

#[test]
fn strategy_switch_lar1_leaves_the_previous_selector_registered() {
    let router = two_deployments();
    let (config, recorded) = switching();
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.0_f64, None)),
    );
    settle(&config, &router).unwrap();
    applied(&router, RoutingStrategy::Lar1, None);
    let settled = settle(&config, &router).unwrap();
    assert_eq!(settled.routing.strategy, RoutingStrategy::Lar1);
    let seen = changes(&recorded);
    assert_eq!(seen.len(), 2);
    assert_eq!(
        strategies(&seen[1]),
        vec![RoutingStrategy::LatencyBasedRouting]
    );
}

#[test]
fn strategy_switch_without_a_kept_dispatch_routes_on_the_applied_value() {
    let router = two_deployments();
    let config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    let boot = AppliedStrategy {
        strategy: RoutingStrategy::SimpleShuffle,
        args: None,
    };
    assert_eq!(settle(&config, &router).unwrap().routing, boot);
    applied(
        &router,
        RoutingStrategy::LatencyBasedRouting,
        Some(latency(0.5_f64, None)),
    );
    let settled = settle(&config, &router).unwrap();
    assert_eq!(
        settled.routing.strategy,
        RoutingStrategy::LatencyBasedRouting
    );
    assert_eq!(settled.routing.args, Some(latency(0.5_f64, None)));
}

struct Measured(Arc<LatencyObservations>);

impl RouteServices for Measured {
    fn latency(&self) -> Option<&LatencyObservations> {
        Some(self.0.as_ref())
    }
}

// a synchronous pick wraps the router's services, so its latency selector must read the same samples
#[test]
fn strategy_switch_synchronous_services_forward_the_latency_service() {
    let service =
        Arc::new(LatencyObservations::new(Settings::default(), Arc::new(|| 0.0_f64)).unwrap());
    let wrapped = SyncRouteServices(Arc::new(Measured(Arc::clone(&service))));
    assert!(ptr::eq(wrapped.latency().unwrap(), service.as_ref()));
}
