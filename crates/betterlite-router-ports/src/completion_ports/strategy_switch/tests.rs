#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_config::sections::routing_groups::{RoutingGroupSettings, RoutingGroupsSettings};
use betterlite_models::decisions::Json;
use betterlite_router::strategy_dispatch::args::SelectorArgs;
use betterlite_router::strategy_dispatch::selector::SelectorState;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::Selection;

use super::{SelectorChanges, StrategySwitch};
use crate::completion_ports::routing::RoutingAdapter;
use crate::completion_ports::tests::applied::install_applied;
use crate::completion_ports::tests::support::{
    Cooldowns, chat_request, entry, parts, routing_config, two_deployments,
};
use crate::proxy_router::router::ProxyRouter;
use futures_util::future::join;

#[derive(Default)]
struct Changes(Mutex<Vec<SelectorState>>);

impl SelectorChanges for Changes {
    fn changed(&self, state: &SelectorState) {
        self.0.lock().unwrap().push(state.clone());
    }
}

fn adapter(router: &Arc<ProxyRouter>, changes: &Arc<Changes>) -> RoutingAdapter {
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.switch = StrategySwitch::from(Arc::clone(changes));
    RoutingAdapter {
        source: Arc::new(Arc::clone(router)),
        config: Arc::new(config),
    }
}

fn latency(router: &ProxyRouter, args: &str) {
    install_applied(
        router,
        &[
            ("routing_strategy", r#""latency-based-routing""#),
            ("routing_strategy_args", args),
        ],
    );
}

async fn pick(routing: &RoutingAdapter) {
    let request = chat_request("chat");
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);
    routing.select(&selection).await.unwrap();
}

#[tokio::test]
async fn strategy_switch_latency_once() {
    let router = two_deployments();
    let changes = Arc::new(Changes::default());
    let routing = adapter(&router, &changes);
    pick(&routing).await;
    changes.0.lock().unwrap().clear();
    latency(&router, "{}");
    join(pick(&routing), pick(&routing)).await;
    let events = changes.0.lock().unwrap();
    let [state] = events.as_slice() else {
        panic!("unexpected changes {events:?}");
    };
    assert_eq!(
        state.selector.unwrap().strategy,
        RoutingStrategy::LatencyBasedRouting
    );
    assert_eq!(state.callbacks, [state.selector.unwrap()]);
}

#[tokio::test]
async fn strategy_switch_args() {
    let router = two_deployments();
    let changes = Arc::new(Changes::default());
    let routing = adapter(&router, &changes);
    latency(&router, "{}");
    pick(&routing).await;
    latency(&router, r#"{"max_latency_list_size":3}"#);
    pick(&routing).await;
    latency(&router, r#"{"ttft_percentile":0}"#);
    pick(&routing).await;
    pick(&routing).await;
    let events = changes.0.lock().unwrap();
    let [initial, updated, kept] = events.as_slice() else {
        panic!("unexpected changes {events:?}");
    };
    let selector = updated.selector.unwrap();
    assert_ne!(initial.selector.unwrap().id, selector.id);
    let SelectorArgs::Latency(args) = selector.args else {
        panic!("expected latency args");
    };
    assert_eq!(args.max_latency_list_size, 3);
    assert_eq!(updated.callbacks, [selector]);
    assert_eq!(kept, updated);
}

#[tokio::test]
async fn strategy_switch_groups() {
    let router = two_deployments();
    let changes = Arc::new(Changes::default());
    let routing = adapter(&router, &changes);
    pick(&routing).await;
    changes.0.lock().unwrap().clear();
    let mut settings = parts(vec![entry("chat", "dep-a", "openai/gpt-4o")]);
    let fields = serde_json::from_str(r#"{"max_latency_list_size":4}"#).unwrap();
    let group = RoutingGroupSettings {
        group_name: "fast".to_owned(),
        models: vec!["chat".to_owned()],
        routing_strategy: "latency-based-routing".to_owned(),
        routing_strategy_args: Some(fields),
        model_priorities: None,
    };
    settings.routing_groups = Some(Box::new(RoutingGroupsSettings {
        groups: vec![group],
    }));
    let grouped = ProxyRouter::build(settings).unwrap();
    *router.indexes.write().unwrap() = grouped.indexes_snapshot();
    pick(&routing).await;
    pick(&routing).await;
    *router.indexes.write().unwrap() = two_deployments().indexes_snapshot();
    pick(&routing).await;
    let events = changes.0.lock().unwrap();
    let [added, removed] = events.as_slice() else {
        panic!("unexpected changes {events:?}");
    };
    let [selector] = added.callbacks.as_slice() else {
        panic!("expected one group selector");
    };
    let SelectorArgs::Latency(args) = selector.args else {
        panic!("expected latency args");
    };
    assert_eq!(args.max_latency_list_size, 4);
    assert!(removed.callbacks.is_empty());
}

#[tokio::test]
async fn strategy_switch_rebuilt() {
    let router = two_deployments();
    let changes = Arc::new(Changes::default());
    let mut routing = adapter(&router, &changes);
    latency(&router, "{}");
    pick(&routing).await;
    let replacement = two_deployments();
    routing.source = Arc::new(Arc::clone(&replacement));
    pick(&routing).await;
    latency(&replacement, "{}");
    pick(&routing).await;
    assert_eq!(changes.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn strategy_switch_lar1() {
    let mut local = entry("chat", "first", "openai/gpt-4o");
    let mut deep = entry("chat", "second", "openai/gpt-4o-mini");
    local
        .model_info
        .insert("type".to_owned(), Json::Text("local".to_owned()));
    deep.model_info
        .insert("type".to_owned(), Json::Text("deep".to_owned()));
    let router = Arc::new(ProxyRouter::build(parts(vec![local, deep])).unwrap());
    let changes = Arc::new(Changes::default());
    let routing = adapter(&router, &changes);
    let request = chat_request("chat");
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);
    let strategy = ("routing_strategy", r#""lar1""#);
    install_applied(&router, &[strategy]);
    let initial = routing.select(&selection).await.unwrap();
    assert_eq!(
        initial.model_info.get("id"),
        Some(&Json::Text("first".to_owned()))
    );
    let thresholds = r#"{"confidence_threshold_low":0.1,"confidence_threshold_medium":0.2,"confidence_threshold_high":0.3}"#;
    install_applied(&router, &[strategy, ("routing_strategy_args", thresholds)]);
    let updated = routing.select(&selection).await.unwrap();
    assert_eq!(
        updated.model_info.get("id"),
        Some(&Json::Text("second".to_owned()))
    );
    assert_eq!(changes.0.lock().unwrap().len(), 2);
}
