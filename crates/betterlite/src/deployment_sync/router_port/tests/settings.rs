use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;

use crate::deployment_sync::ports::DeploymentRouter as _;

use super::{
    apply_ok, assert_groups_error, build, deployment, groups_ok, json, lar1_error, latency_error,
    router, strategy_args_ok, strategy_ok, target_error, update, usage_error,
};

#[tokio::test]
async fn settings_target_runs_only_with_a_live_router() {
    let (_handle, port) = router();
    let called = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&called);
    port.with_settings_target(&mut |_target| {
        flag.store(true, Ordering::SeqCst);
        Ok(())
    })
    .unwrap();
    assert!(!called.load(Ordering::SeqCst));

    port.build(build(Vec::new())).await;
    port.with_settings_target(&mut |_target| {
        flag.store(true, Ordering::SeqCst);
        Ok(())
    })
    .unwrap();
    assert!(called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn settings_target_propagates_the_apply_error() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let result = port.with_settings_target(&mut |_target| {
        Err(RouterSettingsError::Target {
            name: "custom".to_owned(),
            message: "failed".to_owned(),
        })
    });

    let (name, message) = target_error(result);
    assert_eq!(name, "custom");
    assert_eq!(message, "failed");
}

#[tokio::test]
async fn optional_pre_call_checks_accept_null_and_string_lists() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("optional_pre_call_checks", "null")],
    )
    .unwrap();
    update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("optional_pre_call_checks", r#"["a", "b"]"#)],
    )
    .unwrap();
    update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("optional_pre_call_checks", "[]")],
    )
    .unwrap();
}

#[tokio::test]
async fn optional_pre_call_checks_reject_non_string_entries_and_non_lists() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = target_error(update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("optional_pre_call_checks", r#"["a", 1]"#)],
    ));
    assert_eq!(name, "set_optional_pre_call_checks");
    assert_eq!(
        message,
        "optional_pre_call_checks must be a list of strings"
    );

    let (name_2, message_2) = target_error(update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("optional_pre_call_checks", "\"yes\"")],
    ));
    assert_eq!(name_2, "set_optional_pre_call_checks");
    assert!(message_2.contains("must be a list or null, got"));
}

#[tokio::test]
async fn routing_strategy_accepts_every_known_strategy_and_null() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    strategy_ok(&port, r#""simple-shuffle""#);
    strategy_ok(&port, r#""lar1""#);
    strategy_ok(&port, r#""least-busy""#);
    strategy_ok(&port, r#""latency-based-routing""#);
    strategy_ok(&port, r#""cost-based-routing""#);
    strategy_ok(&port, r#""usage-based-routing-v2""#);
    strategy_ok(&port, r#""usage-based-routing""#);
    strategy_ok(&port, r#""provider-budget-routing""#);
    strategy_ok(&port, "null");
}

#[tokio::test]
async fn routing_strategy_rejects_unknown_and_non_string_values() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = target_error(update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("routing_strategy", r#""bogus""#)],
    ));
    assert_eq!(name, "init_routing_strategy");
    assert!(message.contains("Invalid routing_strategy: 'bogus'"));

    let (name_2, message_2) = target_error(update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("routing_strategy", "7")],
    ));
    assert_eq!(name_2, "init_routing_strategy");
    assert!(message_2.contains("routing_strategy must be a string or null"));
}

#[tokio::test]
async fn usage_strategy_accepts_ttl_forms() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    strategy_args_ok(&port, "usage-based-routing", "null");
    let runtime = apply_ok(
        &port,
        &[
            ("routing_strategy", r#""usage-based-routing-v2""#),
            ("routing_strategy_args", "{}"),
        ],
    );
    assert_eq!(
        runtime.values.get("routing_strategy"),
        Some(&json(r#""usage-based-routing-v2""#))
    );
    strategy_args_ok(&port, "usage-based-routing-v2", r#"{"ttl": 30}"#);
    strategy_args_ok(&port, "usage-based-routing", r#"{"ttl": 30.0}"#);
    strategy_args_ok(&port, "usage-based-routing", r#"{"ttl": -5}"#);
    strategy_args_ok(&port, "usage-based-routing", r#"{"ttl": null}"#);
}

#[tokio::test]
async fn usage_strategy_rejects_fractional_and_text_ttls() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = usage_error(&port, r#""ttl": 1.5"#);
    assert_eq!(name, "init_routing_strategy");
    assert!(
        message.contains("router_settings.routing_strategy_args.ttl must be an integer, got 1.5")
    );

    let (name_2, message_2) = usage_error(&port, r#""ttl": "fast""#);
    assert_eq!(name_2, "init_routing_strategy");
    assert!(message_2.contains("must be an integer, got"));
}

#[tokio::test]
async fn usage_strategy_rejects_oversized_ttls() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = usage_error(&port, r#""ttl": 18446744073709551615"#);
    assert_eq!(name, "init_routing_strategy");
    assert!(message.contains("must be an integer"));

    let (name_2, message_2) = usage_error(&port, r#""ttl": 999999999999999999999999.0"#);
    assert_eq!(name_2, "init_routing_strategy");
    assert!(message_2.contains("must be an integer"));
}

#[tokio::test]
async fn usage_strategy_rejects_non_object_arguments() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = target_error(update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[
            ("routing_strategy", r#""usage-based-routing""#),
            ("routing_strategy_args", "[]"),
        ],
    ));
    assert_eq!(name, "init_routing_strategy");
    assert_eq!(
        message,
        "router_settings.routing_strategy_args must be an object, got []"
    );
}

#[tokio::test]
async fn latency_strategy_accepts_defaults_and_valid_arguments() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    strategy_args_ok(&port, "latency-based-routing", "null");
    strategy_args_ok(&port, "latency-based-routing", "{}");
    strategy_args_ok(
        &port,
        "latency-based-routing",
        r#"{"ttl": 1.5, "lowest_latency_buffer": 0.1, "max_latency_list_size": 5, "ttft_percentile": 0.5}"#,
    );
    strategy_args_ok(
        &port,
        "latency-based-routing",
        r#"{"ttl": null, "lowest_latency_buffer": null, "max_latency_list_size": null, "ttft_percentile": null}"#,
    );
    strategy_args_ok(&port, "latency-based-routing", r#"{"ttft_percentile": 1}"#);
}

#[tokio::test]
async fn latency_strategy_rejects_non_number_arguments() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = latency_error(&port, r#""ttl": "slow""#);
    assert_eq!(name, "init_routing_strategy");
    assert!(message.contains("router_settings.routing_strategy_args.ttl must be a number"));

    let (name_2, message_2) = latency_error(&port, r#""lowest_latency_buffer": true"#);
    assert_eq!(name_2, "init_routing_strategy");
    assert!(
        message_2.contains(
            "router_settings.routing_strategy_args.lowest_latency_buffer must be a number"
        )
    );

    let (name_3, message_3) = latency_error(&port, r#""ttft_percentile": "half""#);
    assert_eq!(name_3, "init_routing_strategy");
    assert!(
        message_3
            .contains("router_settings.routing_strategy_args.ttft_percentile must be a number")
    );
}

#[tokio::test]
async fn latency_strategy_rejects_invalid_list_sizes() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = latency_error(&port, r#""max_latency_list_size": 1.5"#);
    assert_eq!(name, "init_routing_strategy");
    assert!(message.contains(
        "router_settings.routing_strategy_args.max_latency_list_size must be an integer"
    ));

    let (name_2, message_2) = latency_error(&port, r#""max_latency_list_size": -1"#);
    assert_eq!(name_2, "init_routing_strategy");
    assert!(message_2.contains(
        "router_settings.routing_strategy_args.max_latency_list_size must be a non-negative 32-bit integer"
    ));

    let (name_3, message_3) = latency_error(&port, r#""max_latency_list_size": 4294967296"#);
    assert_eq!(name_3, "init_routing_strategy");
    assert!(message_3.contains("must be a non-negative 32-bit integer"));
}

#[tokio::test]
async fn latency_strategy_rejects_out_of_range_percentiles() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = latency_error(&port, r#""ttft_percentile": 0"#);
    assert_eq!(name, "init_routing_strategy");
    assert!(message.contains("ttft_percentile must be greater than 0 and at most 1"));

    let (name_2, message_2) = latency_error(&port, r#""ttft_percentile": 1.5"#);
    assert_eq!(name_2, "init_routing_strategy");
    assert!(message_2.contains("ttft_percentile must be greater than 0 and at most 1"));
}

#[tokio::test]
async fn latency_strategy_rejects_non_object_arguments() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = target_error(update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[
            ("routing_strategy", r#""latency-based-routing""#),
            ("routing_strategy_args", "\"fast\""),
        ],
    ));
    assert_eq!(name, "init_routing_strategy");
    assert_eq!(
        message,
        "router_settings.routing_strategy_args must be an object, got \"fast\""
    );
}

#[tokio::test]
async fn lar1_accepts_defaults_and_ordered_thresholds() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    apply_ok(&port, &[("routing_strategy", r#""lar1""#)]);
    strategy_args_ok(&port, "lar1", "null");
    strategy_args_ok(
        &port,
        "lar1",
        r#"{"confidence_threshold_low": 0.1, "confidence_threshold_medium": 0.2, "confidence_threshold_high": 0.3}"#,
    );
    strategy_args_ok(&port, "lar1", r#"{"confidence_threshold_high": 0.9}"#);
}

#[tokio::test]
async fn lar1_ignores_non_number_thresholds_as_defaults() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    strategy_args_ok(
        &port,
        "lar1",
        r#"{"confidence_threshold_low": "bad", "confidence_threshold_medium": null, "confidence_threshold_high": true}"#,
    );
}

#[tokio::test]
async fn lar1_rejects_unordered_thresholds() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = lar1_error(&port, r#"{"confidence_threshold_low": 0}"#);
    assert_eq!(name, "apply_lar1");
    assert!(message.contains("LAR-1 thresholds must satisfy 0 < low < medium < high < 1"));

    let (name_2, message_2) = lar1_error(
        &port,
        r#"{"confidence_threshold_low": 0.3, "confidence_threshold_medium": 0.2}"#,
    );
    assert_eq!(name_2, "apply_lar1");
    assert!(message_2.contains("0 < low < medium < high < 1"));

    let (name_3, message_3) = lar1_error(&port, r#"{"confidence_threshold_low": -1}"#);
    assert_eq!(name_3, "apply_lar1");
    assert!(message_3.contains("0 < low < medium < high < 1"));
}

#[tokio::test]
async fn lar1_rejects_oversized_thresholds() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = lar1_error(
        &port,
        r#"{"confidence_threshold_high": 18446744073709551615}"#,
    );
    assert_eq!(name, "apply_lar1");
    assert!(message.contains("0 < low < medium < high < 1"));
}

#[tokio::test]
async fn lar1_rejects_non_object_thresholds() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;

    let (name, message) = lar1_error(&port, "[]");
    assert_eq!(name, "apply_lar1");
    assert!(message.contains("router_settings.routing_strategy_args must be an object, got []"));
}

#[tokio::test]
async fn updating_strategy_args_after_a_strategy_is_stored_passes() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;
    let mut runtime = RouterRuntimeSettings::default();
    update(
        &port,
        &mut runtime,
        &[("routing_strategy", r#""simple-shuffle""#)],
    )
    .unwrap();

    update(
        &port,
        &mut runtime,
        &[("routing_strategy_args", r#"{"ttl": 1}"#)],
    )
    .unwrap();

    assert_eq!(
        runtime.values.get("routing_strategy_args"),
        Some(&json(r#"{"ttl": 1}"#))
    );
}

#[tokio::test]
async fn routing_groups_accept_valid_entries_and_reset_on_null() {
    let (_handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;

    let runtime = groups_ok(
        &port,
        r#"[{"group_name": "cheap", "models": ["gpt-4o"], "routing_strategy": "simple-shuffle"}]"#,
    );
    assert!(runtime.routing_groups_input.is_some());
    groups_ok(&port, "null");
    groups_ok(&port, "[]");
    groups_ok(
        &port,
        r#"[{"group_name": "urgent", "models": ["gpt-4o"], "routing_strategy": "priority", "model_priorities": {"gpt-4o": 1}}]"#,
    );
    groups_ok(
        &port,
        r#"[{"group_name": "fast", "models": ["gpt-4o"], "routing_strategy": "latency-based-routing", "routing_strategy_args": {"ttft_percentile": 0.5}}]"#,
    );
}

#[tokio::test]
async fn routing_groups_allow_unknown_members_and_shadowing_names() {
    let (_handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;

    groups_ok(
        &port,
        r#"[{"group_name": "future", "models": ["unknown-model"], "routing_strategy": "simple-shuffle"}]"#,
    );
    groups_ok(
        &port,
        r#"[{"group_name": "gpt-4o", "models": ["gpt-4o"], "routing_strategy": "simple-shuffle"}]"#,
    );
}

#[tokio::test]
async fn routing_groups_reject_invalid_shapes() {
    let (_handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;

    let (name, message) = target_error(update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("routing_groups", r#""nope""#)],
    ));
    assert_eq!(name, "init_routing_groups");
    assert_eq!(
        message,
        "routing_groups must be a list of objects, got \"nope\""
    );

    let (name_2, message_2) = target_error(update(
        &port,
        &mut RouterRuntimeSettings::default(),
        &[("routing_groups", "[1]")],
    ));
    assert_eq!(name_2, "init_routing_groups");
    assert_eq!(message_2, "routing_groups[0] must be an object");
}

#[tokio::test]
async fn routing_groups_reject_invalid_members_and_strategies() {
    let (_handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;

    assert_groups_error(
        &port,
        r#"[{"group_name": "", "models": ["gpt-4o"], "routing_strategy": "simple-shuffle"}]"#,
        "group_name must be non-empty",
    );
    assert_groups_error(
        &port,
        r#"[{"group_name": "one", "models": ["gpt-4o"], "routing_strategy": "simple-shuffle"}, {"group_name": "one", "models": ["gpt-4o"], "routing_strategy": "simple-shuffle"}]"#,
        "group names must be unique",
    );
    assert_groups_error(
        &port,
        r#"[{"group_name": "bad", "models": ["gpt-4o"], "routing_strategy": "bogus"}]"#,
        "Invalid routing_strategy",
    );
}

#[tokio::test]
async fn routing_groups_reject_bad_arguments_and_shadowing_priority() {
    let (_handle, port) = router();
    port.build(build(vec![deployment("gpt-4o", "dep-1")])).await;

    assert_groups_error(
        &port,
        r#"[{"group_name": "slow", "models": ["gpt-4o"], "routing_strategy": "latency-based-routing", "routing_strategy_args": {"ttft_percentile": 2}}]"#,
        "ttft_percentile must be greater than 0",
    );
    assert_groups_error(
        &port,
        r#"[{"group_name": "gpt-4o", "models": ["gpt-4o"], "routing_strategy": "priority", "model_priorities": {"gpt-4o": 1}}]"#,
        "Priority routing group names must not shadow",
    );
}
