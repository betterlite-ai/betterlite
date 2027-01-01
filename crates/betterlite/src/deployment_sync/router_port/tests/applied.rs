use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_router::router_runtime_settings::applied::AppliedStrategy;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use rstest::rstest;

use crate::deployment_sync::ports::DeploymentRouter as _;

use super::{build, deployment, json, router, target_error, update};

#[tokio::test]
async fn applied_router_settings_row_lands_on_the_live_router() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let mut runtime = RouterRuntimeSettings::default();
    update(
        &port,
        &mut runtime,
        &[
            ("cooldown_time", "60"),
            ("num_retries", "3"),
            ("fallbacks", r#"[{"chat":["backup"]}]"#),
        ],
    )
    .unwrap();
    let applied = handle.get().unwrap().applied_settings();
    assert_eq!(applied.cooldown_time, Some(Seconds(60.0_f64)));
    assert_eq!(applied.num_retries, Some(3_i64));
    let fallbacks = serde_json::to_value(applied.fallbacks.as_ref().unwrap()).unwrap();
    assert_eq!(fallbacks, json(r#"[{"chat":["backup"]}]"#));
    assert_eq!(applied.allowed_fails, None);
}

#[tokio::test]
async fn applied_values_keep_the_earlier_update_when_the_next_one_names_other_keys() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let mut runtime = RouterRuntimeSettings::default();
    update(&port, &mut runtime, &[("cooldown_time", "60")]).unwrap();
    update(&port, &mut runtime, &[("allowed_fails", "2")]).unwrap();
    let applied = handle.get().unwrap().applied_settings();
    assert_eq!(applied.cooldown_time, Some(Seconds(60.0_f64)));
    assert_eq!(applied.allowed_fails, Some(2_u32));
}

#[tokio::test]
async fn applied_values_refuse_a_fallback_chain_that_does_not_parse() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let mut runtime = RouterRuntimeSettings::default();
    let (name, _message) = target_error(update(
        &port,
        &mut runtime,
        &[("fallbacks", r#"[{"chat":"backup"}]"#)],
    ));
    assert_eq!(name, "fallbacks");
    assert_eq!(handle.get().unwrap().applied_settings().fallbacks, None);
}

const GROUP: &str =
    r#"[{"group_name":"team","models":["chat"],"routing_strategy":"simple-shuffle"}]"#;
const PRIORITY: &str = r#"[{"group_name":"first","models":["chat"],"routing_strategy":"priority","model_priorities":{"chat":1}}]"#;

#[tokio::test]
async fn indexes_database_row_replaces_aliases_and_groups() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let live = handle.get().unwrap();
    let mut runtime = RouterRuntimeSettings::default();
    update(
        &port,
        &mut runtime,
        &[
            ("routing_groups", GROUP),
            ("model_group_alias", r#"{"fast":"chat"}"#),
        ],
    )
    .unwrap();
    let old = live.indexes_snapshot();
    assert_eq!(old.aliases.get("fast").unwrap().resolved(), Some("chat"));
    assert!(old.routing_groups.callable_group("team").is_some());
    update(
        &port,
        &mut runtime,
        &[("model_group_alias", r#"{"urgent":"first"}"#)],
    )
    .unwrap();
    update(&port, &mut runtime, &[("routing_groups", PRIORITY)]).unwrap();
    let current = live.indexes_snapshot();
    assert!(current.routing_groups.is_priority_group("urgent"));
    assert!(current.routing_groups.callable_group("team").is_none());
    assert!(!current.aliases.contains_key("fast"));
    update(&port, &mut runtime, &[("routing_groups", "null")]).unwrap();
    let cleared = live.indexes_snapshot();
    assert!(cleared.routing_groups.callable_group("first").is_none());
    assert_eq!(cleared.aliases, current.aliases);
}

#[tokio::test]
async fn indexes_invalid_priority_keeps_groups_and_publishes_other_keys() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let mut runtime = RouterRuntimeSettings::default();
    update(&port, &mut runtime, &[("routing_groups", GROUP)]).unwrap();
    let (name, message) = target_error(update(
        &port,
        &mut runtime,
        &[
            ("routing_groups", PRIORITY),
            ("model_group_alias", r#"{"first":"chat"}"#),
            ("enable_tag_filtering", "true"),
        ],
    ));
    assert_eq!(name, "init_routing_groups");
    assert!(message.contains("must not shadow"));
    let live = handle.get().unwrap();
    let indexes = live.indexes_snapshot();
    assert!(indexes.routing_groups.callable_group("team").is_some());
    assert_eq!(
        indexes.aliases.get("first").unwrap().resolved(),
        Some("chat")
    );
    assert_eq!(live.applied_settings().enable_tag_filtering, Some(true));
    assert_eq!(runtime.routing_groups_input, Some(json(GROUP)));
}

#[tokio::test]
async fn indexes_alias_updates_change_shadowing_and_priority_lookups() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let live = handle.get().unwrap();
    let mut runtime = RouterRuntimeSettings::default();
    update(&port, &mut runtime, &[("routing_groups", PRIORITY)]).unwrap();
    update(
        &port,
        &mut runtime,
        &[("model_group_alias", r#"{"urgent":"first"}"#)],
    )
    .unwrap();
    assert!(
        live.indexes_snapshot()
            .routing_groups
            .is_priority_group("urgent")
    );
    update(
        &port,
        &mut runtime,
        &[("model_group_alias", r#"{"first":"chat"}"#)],
    )
    .unwrap();
    assert!(
        live.indexes_snapshot()
            .routing_groups
            .callable_group("first")
            .is_none()
    );
    update(&port, &mut runtime, &[("model_group_alias", "{}")]).unwrap();
    let after = live.indexes_snapshot();
    assert!(after.routing_groups.is_priority_group("first"));
    assert!(!after.routing_groups.is_priority_group("urgent"));
    assert!(after.aliases.is_empty());
}

const SHUFFLE: Option<AppliedStrategy> = Some(AppliedStrategy {
    strategy: RoutingStrategy::SimpleShuffle,
    args: None,
});

#[tokio::test]
async fn strategy_switch_simple_shuffle_row_lands_in_the_applied_value() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let live = handle.get().unwrap();
    assert_eq!(live.applied_settings().strategy, None);
    let mut runtime = RouterRuntimeSettings::default();
    update(
        &port,
        &mut runtime,
        &[
            ("routing_strategy", r#""simple-shuffle""#),
            ("routing_strategy_args", r#"{"ttl": 5}"#),
        ],
    )
    .unwrap();
    assert_eq!(live.applied_settings().strategy, SHUFFLE);
}

#[rstest]
#[case::lar1("lar1", RoutingStrategy::Lar1)]
#[case::least_busy("least-busy", RoutingStrategy::LeastBusy)]
#[case::latency("latency-based-routing", RoutingStrategy::LatencyBasedRouting)]
#[case::cost("cost-based-routing", RoutingStrategy::CostBasedRouting)]
#[case::usage_v2("usage-based-routing-v2", RoutingStrategy::UsageBasedRoutingV2)]
#[case::usage("usage-based-routing", RoutingStrategy::UsageBasedRouting)]
#[case::provider_budget("provider-budget-routing", RoutingStrategy::ProviderBudgetRouting)]
#[tokio::test]
async fn strategy_switch_publishes_strategy_and_retry_count(
    #[case] strategy: &str,
    #[case] expected: RoutingStrategy,
) {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let live = handle.get().unwrap();
    let mut runtime = RouterRuntimeSettings::default();
    update(
        &port,
        &mut runtime,
        &[("routing_strategy", r#""simple-shuffle""#)],
    )
    .unwrap();
    assert_eq!(live.applied_settings().strategy, SHUFFLE);
    let quoted = serde_json::to_string(strategy).unwrap();
    update(
        &port,
        &mut runtime,
        &[("routing_strategy", quoted.as_str()), ("num_retries", "4")],
    )
    .unwrap();
    let applied = live.applied_settings();
    assert_eq!(applied.strategy.unwrap().strategy, expected);
    assert_eq!(applied.num_retries, Some(4_i64));
    assert_eq!(runtime.values.get("routing_strategy"), Some(&json(&quoted)));
}

#[tokio::test]
async fn invalid_strategy_keeps_the_applied_settings() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")])).await;
    let mut runtime = RouterRuntimeSettings::default();
    update(
        &port,
        &mut runtime,
        &[("routing_strategy", r#""simple-shuffle""#)],
    )
    .unwrap();
    let (name, message) = target_error(update(
        &port,
        &mut runtime,
        &[("routing_strategy", r#""bogus""#), ("num_retries", "4")],
    ));
    assert_eq!(name, "init_routing_strategy");
    assert!(message.contains("Invalid routing_strategy: 'bogus'"));
    let applied = handle.get().unwrap().applied_settings();
    assert_eq!(applied.strategy, SHUFFLE);
    assert_eq!(applied.num_retries, None);
    assert_eq!(
        runtime.values.get("routing_strategy"),
        Some(&json(r#""simple-shuffle""#))
    );
}
