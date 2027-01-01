use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use serde_json::json;

use super::{Recorder, object, pairs};
use crate::cooldown_decisions::failure::{FailureClass, Seconds};
use crate::router_runtime_settings::RouterRuntimeSettings;
use crate::router_runtime_settings::applied::{AppliedSettings, AppliedStrategy};
use crate::router_runtime_settings::error::RouterSettingsError;
use crate::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use crate::static_eligibility::optional::OptionalPreCallCheck;
use crate::strategy_dispatch::args::{LatencyArgs, SelectorArgs, UsageArgs};
use crate::strategy_dispatch::strategy::RoutingStrategy;

fn values(entries: Vec<(&str, JsonValue)>) -> BTreeMap<String, JsonValue> {
    pairs(entries).into_iter().collect()
}

fn chain(group: &str, target: &str) -> JsonValue {
    json!([object(vec![(group, json!([target]))])])
}

fn published_once(recorder: &Recorder) -> &BTreeMap<String, JsonValue> {
    let [published] = recorder.published.as_slice() else {
        panic!("one pass publishes once, got {:?}", recorder.published);
    };
    published
}

fn every_live_key() -> BTreeMap<String, JsonValue> {
    values(vec![
        ("allowed_fails", json!(2_i64)),
        ("cooldown_time", json!(60_i64)),
        ("num_retries", json!(3_i64)),
        ("timeout", json!(30_i64)),
        ("retry_after", json!(4_i64)),
        (
            "retry_policy",
            object(vec![("TimeoutErrorRetries", json!(5_i64))]),
        ),
        (
            "model_group_retry_policy",
            object(vec![(
                "chat",
                object(vec![("RateLimitErrorRetries", json!(1_i64))]),
            )]),
        ),
        ("fallbacks", chain("chat", "backup")),
        ("context_window_fallbacks", chain("chat", "long")),
        ("max_retries", json!(9_i64)),
        ("routing_strategy", json!("simple-shuffle")),
    ])
}

#[test]
fn applied_values_parse_every_live_key() {
    let applied = AppliedSettings::from_values(&every_live_key()).unwrap();
    assert_eq!(applied.allowed_fails, Some(2_u32));
    assert_eq!(applied.cooldown_time, Some(Seconds(60.0_f64)));
    assert_eq!(applied.num_retries, Some(3_i64));
    assert_eq!(applied.timeout, Some(TimeoutSeconds(30.0_f64)));
    assert_eq!(applied.retry_after, Some(4.0_f64));
    let global = applied.retry_policy.as_ref().unwrap();
    assert_eq!(global.retries_for(FailureClass::Timeout, None), Some(5_i64));
    assert_eq!(global.retries_for(FailureClass::RateLimit, None), None);
    let groups = applied.model_group_retry_policy.as_ref().unwrap();
    let group = groups.get("chat").unwrap();
    assert_eq!(
        group.retries_for(FailureClass::RateLimit, None),
        Some(1_i64)
    );
    let fallbacks = serde_json::to_value(applied.fallbacks.as_ref().unwrap()).unwrap();
    assert_eq!(fallbacks, chain("chat", "backup"));
    let window = serde_json::to_value(applied.context_window_fallbacks.as_ref().unwrap()).unwrap();
    assert_eq!(window, chain("chat", "long"));
}

#[test]
fn applied_values_leave_unset_keys_to_the_startup_value() {
    let applied =
        AppliedSettings::from_values(&values(vec![("num_retries", json!(0_i64))])).unwrap();
    assert_eq!(applied.num_retries, Some(0_i64));
    assert_eq!(applied.allowed_fails, None);
    assert_eq!(applied.cooldown_time, None);
    assert_eq!(applied.timeout, None);
    assert_eq!(applied.retry_after, None);
    assert_eq!(applied.retry_policy, None);
    assert_eq!(applied.model_group_retry_policy, None);
    assert_eq!(applied.fallbacks, None);
    assert_eq!(applied.context_window_fallbacks, None);
}

#[test]
fn applied_values_take_the_int_truncation() {
    let mut router = RouterRuntimeSettings::default();
    let mut recorder = Recorder::default();
    let kwargs = pairs(vec![
        ("cooldown_time", json!(30.9_f64)),
        ("timeout", json!("45")),
        ("num_retries", json!(2.7_f64)),
        ("allowed_fails", json!(1.9_f64)),
    ]);
    router.update_settings(&mut recorder, &kwargs).unwrap();
    let applied = AppliedSettings::from_values(published_once(&recorder)).unwrap();
    assert_eq!(applied.cooldown_time, Some(Seconds(30.0_f64)));
    assert_eq!(applied.timeout, Some(TimeoutSeconds(45.0_f64)));
    assert_eq!(applied.num_retries, Some(2_i64));
    assert_eq!(applied.allowed_fails, Some(1_u32));
}

#[test]
fn applied_values_clear_a_null_policy_and_chain() {
    let stored = values(vec![
        ("retry_policy", JsonValue::Null),
        ("model_group_retry_policy", JsonValue::Null),
        ("fallbacks", JsonValue::Null),
        ("context_window_fallbacks", json!([])),
    ]);
    let applied = AppliedSettings::from_values(&stored).unwrap();
    let cleared = applied.retry_policy.as_ref().unwrap();
    assert_eq!(cleared.retries_for(FailureClass::Timeout, Some(404)), None);
    assert_eq!(applied.model_group_retry_policy, Some(BTreeMap::new()));
    assert_eq!(applied.fallbacks, Some(Vec::new()));
    assert_eq!(applied.context_window_fallbacks, Some(Vec::new()));
}

#[test]
fn applied_values_name_an_invalid_retry_policy() {
    let stored = values(vec![(
        "retry_policy",
        object(vec![("TimeoutErrorRetries", json!("many"))]),
    )]);
    let Err(RouterSettingsError::Target { name, message }) = AppliedSettings::from_values(&stored)
    else {
        panic!("an invalid retry policy stops the update");
    };
    assert_eq!(name, "retry_policy");
    assert!(message.contains("TimeoutErrorRetries"), "{message}");
}

#[rstest]
#[case::allowed_fails("allowed_fails", json!("two"))]
#[case::cooldown_time("cooldown_time", json!("soon"))]
#[case::timeout("timeout", json!(-5_i64))]
#[case::num_retries("num_retries", json!(1.5_f64))]
#[case::model_group_retry_policy("model_group_retry_policy", json!(["chat"]))]
#[case::fallbacks("fallbacks", json!(["backup"]))]
#[case::context_window_fallbacks("context_window_fallbacks", json!("long"))]
fn applied_values_name_each_key_that_does_not_parse(#[case] key: &str, #[case] value: JsonValue) {
    let stored = values(vec![(key, value)]);
    let Err(RouterSettingsError::Target { name, message }) = AppliedSettings::from_values(&stored)
    else {
        panic!("{key} parses");
    };
    assert_eq!(name, key, "{message}");
}

#[test]
fn applied_values_publish_after_a_clean_pass() {
    let mut router = RouterRuntimeSettings::default();
    let mut recorder = Recorder::default();
    let kwargs = pairs(vec![
        ("num_retries", json!(3_i64)),
        ("fallbacks", chain("chat", "backup")),
    ]);
    router.update_settings(&mut recorder, &kwargs).unwrap();
    assert_eq!(published_once(&recorder), &router.values);
    assert_eq!(router.values.get("num_retries"), Some(&json!(3_i64)));
}

#[test]
fn applied_values_publish_the_earlier_keys_before_a_failing_pair() {
    let mut router = RouterRuntimeSettings::default();
    let mut recorder = Recorder::default();
    let kwargs = pairs(vec![
        ("cooldown_time", json!(60_i64)),
        ("timeout", json!("soon")),
        ("num_retries", json!(3_i64)),
    ]);
    let Err(RouterSettingsError::NotAnInteger { key }) =
        router.update_settings(&mut recorder, &kwargs)
    else {
        panic!("a timeout that is no integer stops the update");
    };
    assert_eq!(key, "timeout");
    let published = published_once(&recorder);
    assert_eq!(published.get("cooldown_time"), Some(&json!(60_i64)));
    assert!(!published.contains_key("timeout"));
    assert!(!published.contains_key("num_retries"));
}

#[test]
fn applied_values_treat_a_negative_allowed_fails_as_zero() {
    let stored = values(vec![("allowed_fails", json!(-1_i64))]);
    let applied = AppliedSettings::from_values(&stored).unwrap();
    assert_eq!(applied.allowed_fails, Some(0_u32));
}

fn checks_of(value: JsonValue) -> Option<Vec<OptionalPreCallCheck>> {
    let stored = values(vec![("optional_pre_call_checks", value)]);
    AppliedSettings::from_values(&stored)
        .unwrap()
        .optional_pre_call_checks
}

#[test]
fn applied_checks_parse_the_list_in_its_order() {
    assert_eq!(
        checks_of(json!(["enforce_model_rate_limits", "prompt_caching"])),
        Some(vec![
            OptionalPreCallCheck::EnforceModelRateLimits,
            OptionalPreCallCheck::PromptCaching,
        ])
    );
}

// set_optional_pre_call_checks returns on None, and a router that never saw the key keeps its startup checks
#[test]
fn applied_checks_leave_a_null_and_an_absent_list_unset() {
    assert_eq!(checks_of(JsonValue::Null), None);
    let applied =
        AppliedSettings::from_values(&values(vec![("num_retries", json!(1_i64))])).unwrap();
    assert_eq!(applied.optional_pre_call_checks, None);
}

// add_optional_pre_call_checks builds nothing for a name outside the literal, and an empty list still drops the toggleable checks
#[test]
fn applied_checks_skip_an_unknown_name() {
    assert_eq!(
        checks_of(json!(["no_such_check", "session_affinity"])),
        Some(vec![OptionalPreCallCheck::SessionAffinity])
    );
    assert_eq!(checks_of(json!(["no_such_check"])), Some(Vec::new()));
    assert_eq!(checks_of(json!([])), Some(Vec::new()));
}

#[rstest]
#[case::a_bare_name(json!("prompt_caching"))]
#[case::a_number_entry(json!(["prompt_caching", 1_i64]))]
fn applied_checks_name_a_list_that_does_not_parse(#[case] value: JsonValue) {
    let stored = values(vec![("optional_pre_call_checks", value)]);
    let Err(RouterSettingsError::Target { name, message }) = AppliedSettings::from_values(&stored)
    else {
        panic!("the list parses");
    };
    assert_eq!(name, "optional_pre_call_checks", "{message}");
}

// update_settings stores the list it handed set_optional_pre_call_checks, and a later null keeps it
#[test]
fn applied_checks_reach_the_published_values() {
    let mut router = RouterRuntimeSettings::default();
    let mut recorder = Recorder::default();
    let listed = pairs(vec![(
        "optional_pre_call_checks",
        json!(["prompt_caching"]),
    )]);
    router.update_settings(&mut recorder, &listed).unwrap();
    let applied = AppliedSettings::from_values(published_once(&recorder)).unwrap();
    assert_eq!(
        applied.optional_pre_call_checks,
        Some(vec![OptionalPreCallCheck::PromptCaching])
    );
    let mut later = Recorder::default();
    let cleared = pairs(vec![("optional_pre_call_checks", JsonValue::Null)]);
    router.update_settings(&mut later, &cleared).unwrap();
    let kept = AppliedSettings::from_values(published_once(&later)).unwrap();
    assert_eq!(
        kept.optional_pre_call_checks,
        Some(vec![OptionalPreCallCheck::PromptCaching])
    );
}

#[test]
fn applied_flags_parse_the_router_sections() {
    let aliases = object(vec![
        ("plain", json!("chat")),
        (
            "private",
            object(vec![("model", json!("other")), ("hidden", json!(true))]),
        ),
    ]);
    let settings = values(vec![
        ("model_group_alias", aliases),
        ("enable_weighted_failover", json!(true)),
        ("enable_tag_filtering", json!(false)),
        ("tag_routing_prefix", json!("route:")),
    ]);
    let applied = AppliedSettings::from_values(&settings).unwrap();
    let groups = applied.model_group_alias.unwrap();
    let plain = groups.get("plain").unwrap();
    assert_eq!(plain.model, "chat");
    assert!(!plain.hidden);
    let private = groups.get("private").unwrap();
    assert_eq!(private.model, "other");
    assert!(private.hidden);
    assert_eq!(applied.enable_weighted_failover, Some(true));
    assert_eq!(applied.enable_tag_filtering, Some(false));
    assert_eq!(applied.tag_routing_prefix.as_deref(), Some("route:"));
}

#[test]
fn applied_flags_distinguish_absence_and_resets() {
    let initial = AppliedSettings::from_values(&BTreeMap::new()).unwrap();
    assert_eq!(initial.model_group_alias, None);
    assert_eq!(initial.enable_weighted_failover, None);
    assert_eq!(initial.enable_tag_filtering, None);
    assert_eq!(initial.tag_routing_prefix, None);
    let settings = values(vec![
        ("model_group_alias", JsonValue::Null),
        ("enable_weighted_failover", JsonValue::Null),
        ("enable_tag_filtering", json!(true)),
        ("tag_routing_prefix", json!("")),
    ]);
    let applied = AppliedSettings::from_values(&settings).unwrap();
    assert!(applied.model_group_alias.unwrap().is_empty());
    assert_eq!(applied.enable_weighted_failover, Some(false));
    assert_eq!(applied.enable_tag_filtering, Some(true));
    assert_eq!(applied.tag_routing_prefix.as_deref(), Some(""));
    let resets = AppliedSettings::from_values(&values(vec![
        ("enable_tag_filtering", JsonValue::Null),
        ("tag_routing_prefix", JsonValue::Null),
    ]))
    .unwrap();
    assert_eq!(resets.enable_tag_filtering, Some(false));
    assert_eq!(resets.tag_routing_prefix.as_deref(), Some(""));
}

#[rstest]
#[case::alias("model_group_alias", object(vec![("a", object(vec![("model", json!("g"))]))]))]
#[case::failover("enable_weighted_failover", json!("yes"))]
#[case::tags("enable_tag_filtering", json!([]))]
#[case::prefix("tag_routing_prefix", json!(false))]
fn applied_flags_reject_invalid_values(#[case] key: &str, #[case] value: JsonValue) {
    let bad = values(vec![(key, value)]);
    let error = AppliedSettings::from_values(&bad).unwrap_err();
    assert!(matches!(error, RouterSettingsError::Target { name, .. } if name == key));
}

fn applied(strategy: RoutingStrategy, args: Option<SelectorArgs>) -> AppliedStrategy {
    AppliedStrategy { strategy, args }
}

fn usage(ttl_seconds: i64) -> SelectorArgs {
    SelectorArgs::Usage(UsageArgs { ttl_seconds })
}

fn ttl(seconds: JsonValue) -> JsonValue {
    object(vec![("ttl", seconds)])
}

fn latency_args() -> JsonValue {
    object(vec![
        ("ttl", json!(1.5_f64)),
        ("lowest_latency_buffer", json!(0.1_f64)),
        ("max_latency_list_size", json!(5_i64)),
        ("ttft_percentile", json!(0.5_f64)),
    ])
}

#[rstest]
#[case::absent(vec![], None)]
#[case::null(vec![("routing_strategy", JsonValue::Null)], None)]
#[case::shuffle_ignores_args(
    vec![("routing_strategy", json!("simple-shuffle")), ("routing_strategy_args", ttl(json!(5_i64)))],
    Some(applied(RoutingStrategy::SimpleShuffle, None))
)]
#[case::least_busy(vec![("routing_strategy", json!("least-busy"))], Some(applied(RoutingStrategy::LeastBusy, None)))]
#[case::usage_default(
    vec![("routing_strategy", json!("usage-based-routing"))],
    Some(applied(RoutingStrategy::UsageBasedRouting, None))
)]
#[case::usage_ttl(
    vec![("routing_strategy", json!("usage-based-routing")), ("routing_strategy_args", ttl(json!(30_i64)))],
    Some(applied(RoutingStrategy::UsageBasedRouting, Some(usage(30_i64))))
)]
#[case::usage_v2_default(
    vec![("routing_strategy", json!("usage-based-routing-v2")), ("routing_strategy_args", JsonValue::Null)],
    Some(applied(RoutingStrategy::UsageBasedRoutingV2, Some(usage(60_i64))))
)]
#[case::usage_v2_ttl(
    vec![("routing_strategy", json!("usage-based-routing-v2")), ("routing_strategy_args", ttl(json!(30_i64)))],
    Some(applied(RoutingStrategy::UsageBasedRoutingV2, Some(usage(30_i64))))
)]
#[case::usage_v2_last_signed_ttl(
    vec![("routing_strategy", json!("usage-based-routing-v2")), ("routing_strategy_args", ttl(json!(i64::MAX)))],
    Some(applied(RoutingStrategy::UsageBasedRoutingV2, Some(usage(i64::MAX))))
)]
#[case::usage_v2_zero_ttl(
    vec![("routing_strategy", json!("usage-based-routing-v2")), ("routing_strategy_args", ttl(json!(0_i64)))],
    Some(applied(RoutingStrategy::UsageBasedRoutingV2, Some(usage(0_i64))))
)]
#[case::usage_v2_past_i64(
    vec![("routing_strategy", json!("usage-based-routing-v2")), ("routing_strategy_args", ttl(json!(u64::MAX)))],
    Some(applied(RoutingStrategy::UsageBasedRoutingV2, Some(usage(i64::MAX))))
)]
#[case::latency_default(
    vec![("routing_strategy", json!("latency-based-routing"))],
    Some(applied(RoutingStrategy::LatencyBasedRouting, Some(SelectorArgs::Latency(LatencyArgs::default()))))
)]
#[case::latency_args(
    vec![("routing_strategy", json!("latency-based-routing")), ("routing_strategy_args", latency_args())],
    Some(applied(
        RoutingStrategy::LatencyBasedRouting,
        Some(SelectorArgs::Latency(LatencyArgs {
            ttl_seconds: 1.5_f64,
            lowest_latency_buffer: 0.1_f64,
            max_latency_list_size: 5_u32,
            ttft_percentile: Some(0.5_f64),
        }))
    ))
)]
fn applied_strategy_reads_the_stored_strategy_and_its_args(
    #[case] stored: Vec<(&str, JsonValue)>,
    #[case] expected: Option<AppliedStrategy>,
) {
    let applied = AppliedSettings::from_values(&values(stored)).unwrap();
    assert_eq!(applied.strategy, expected);
}

#[rstest]
#[case::not_text(json!(7_i64), JsonValue::Null, "7 is not a routing strategy name")]
#[case::unknown(json!("bogus"), JsonValue::Null, "Invalid routing_strategy: 'bogus'")]
#[case::text_ttl(json!("usage-based-routing"), ttl(json!("fast")), "routing_strategy_args.ttl")]
#[case::negative_list_size(
    json!("latency-based-routing"),
    object(vec![("max_latency_list_size", json!(-1_i64))]),
    "routing_strategy_args.max_latency_list_size"
)]
#[case::list_size_past_u32(
    json!("latency-based-routing"),
    object(vec![("max_latency_list_size", json!(0x1_0000_0000_i64))]),
    "routing_strategy_args.max_latency_list_size"
)]
fn applied_strategy_names_a_strategy_that_does_not_parse(
    #[case] strategy: JsonValue,
    #[case] args: JsonValue,
    #[case] expected: &str,
) {
    let stored = values(vec![
        ("routing_strategy", strategy),
        ("routing_strategy_args", args),
    ]);
    let Err(RouterSettingsError::Target { name, message }) = AppliedSettings::from_values(&stored)
    else {
        panic!("the strategy parses");
    };
    assert_eq!(name, "routing_strategy");
    assert!(message.contains(expected), "{message}");
}
