#![cfg(test)]

use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::sections::guardrail_params::decision_check::DecisionCheckAction;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use rstest::rstest;
use tokio::sync::Semaphore;

use super::{DecisionModelArgs, initialize_decision_model};

fn params(extra: &str) -> LitellmParams {
    let json = format!(
        r#"{{"guardrail":"decision_model","mode":"pre_call","decision_model":"judge","checks":[{{"name":"risk","instructions":"check"}}]{extra}}}"#
    );
    decode_litellm_params(json.as_bytes()).unwrap()
}

#[rstest]
#[case::absent("")]
#[case::nulls(r#","max_input_chars":null,"max_concurrent_decision_calls":null,"streaming_sampling_rate":null,"streaming_end_of_stream_only":null,"unreachable_fallback":null"#)]
fn defaults(#[case] extra: &str) {
    let mut config = params(extra);
    config.base.fields.unreachable_fallback = UnreachableFallback::FailOpen;
    let args = initialize_decision_model(&config, "guard").unwrap();
    assert_eq!(args.guardrail_name, "guard");
    assert_eq!(args.decision_model, "judge");
    assert_eq!(
        args.event_hook,
        LitellmParamsMode::One("pre_call".to_owned())
    );
    assert_eq!(args.unreachable_fallback, UnreachableFallback::FailClosed);
    assert_eq!(args.timeout, None);
    assert!(!args.default_on);
    assert_eq!(args.max_input_chars.get(), 24_000);
    assert_eq!(args.max_concurrent_decision_calls.get(), 8);
    assert!(!args.streaming_end_of_stream_only);
    assert_eq!(args.streaming_sampling_rate, 5);
    assert_eq!(args.checks[0].action, DecisionCheckAction::Block);
    assert_eq!(Some(args.checks[0].threshold), Some(0.7_f64));
}

#[test]
fn explicit_settings() {
    let config = params(
        r#","default_on":true,"timeout":2.5,"unreachable_fallback":"fail_open","max_input_chars":1,"max_concurrent_decision_calls":1,"streaming_end_of_stream_only":true,"streaming_sampling_rate":1"#,
    );
    let args = initialize_decision_model(&config, "guard").unwrap();
    assert!(args.default_on);
    assert_eq!(args.timeout, Some(2.5_f64));
    assert_eq!(args.unreachable_fallback, UnreachableFallback::FailOpen);
    assert_eq!(args.max_input_chars.get(), 1);
    assert_eq!(args.max_concurrent_decision_calls.get(), 1);
    assert!(args.streaming_end_of_stream_only);
    assert_eq!(args.streaming_sampling_rate, 1);
}

#[rstest]
#[case::many(r#"["post_call","during_call"]"#)]
#[case::tagged(r#"{"tags":{"chat":"post_call"},"default":"pre_call"}"#)]
#[case::one(r#""during_call""#)]
fn configured_mode(#[case] mode: &str) {
    let mut config = params("");
    config.mode = serde_json::from_str(mode).unwrap();
    let args = initialize_decision_model(&config, "guard").unwrap();
    assert_eq!(args.event_hook, config.mode);
}

#[rstest]
#[case::end(
    r#","streaming_end_of_stream_only":1"#,
    "streaming_end_of_stream_only must be a boolean"
)]
#[case::bool(
    r#","streaming_sampling_rate":true"#,
    "streaming_sampling_rate must be an integer"
)]
#[case::float(
    r#","streaming_sampling_rate":1.5"#,
    "streaming_sampling_rate must be an integer"
)]
#[case::zero(
    r#","streaming_sampling_rate":0"#,
    "streaming_sampling_rate must be at least 1"
)]
#[case::negative(
    r#","streaming_sampling_rate":-1"#,
    "streaming_sampling_rate must be at least 1"
)]
fn invalid_streaming(#[case] extra: &str, #[case] message: &str) {
    let error = initialize_decision_model(&params(extra), "guard").unwrap_err();
    assert!(error.to_string().contains(message));
}

#[test]
fn required_fields() {
    let mut config = params("");
    assert!(
        initialize_decision_model(&config, "")
            .unwrap_err()
            .to_string()
            .contains("guardrail_name")
    );
    config.checks = None;
    assert!(
        initialize_decision_model(&config, "guard")
            .unwrap_err()
            .to_string()
            .starts_with("decision_model guardrail has invalid checks:")
    );
    config.decision_model = Some(String::new());
    assert_eq!(
        initialize_decision_model(&config, "guard")
            .unwrap_err()
            .to_string(),
        "decision_model guardrail requires decision_model in litellm_params"
    );
}

#[test]
fn check_invariants() {
    let args = initialize_decision_model(&params(""), "guard").unwrap();
    let check = args.checks[0].clone();
    let build = |checks| DecisionModelArgs::new("guard", "judge", checks);
    assert_eq!(
        build(Vec::new()).unwrap_err().to_string(),
        "decision_model guardrail requires at least one check"
    );
    assert_eq!(
        build(vec![check.clone(); 129]).unwrap_err().to_string(),
        "decision_model guardrail supports at most 128 checks, got 129"
    );
    assert_eq!(
        build(vec![check.clone(); 2]).unwrap_err().to_string(),
        "decision_model guardrail check names must be unique"
    );
    let checks = (0_u8..128)
        .map(|index| {
            let mut item = check.clone();
            item.name = index.to_string();
            item
        })
        .collect();
    let maximum = build(checks).unwrap();
    assert_eq!(maximum.checks.len(), 128);
    assert_eq!(maximum.event_hook, args.event_hook);
}

#[test]
fn semaphore_capacity() {
    let limit = Semaphore::MAX_PERMITS;
    let maximum = params(&format!(r#","max_concurrent_decision_calls":{limit}"#));
    initialize_decision_model(&maximum, "guard").unwrap();
    let excess = limit.checked_add(1).unwrap();
    let invalid = params(&format!(r#","max_concurrent_decision_calls":{excess}"#));
    assert!(
        initialize_decision_model(&invalid, "guard")
            .unwrap_err()
            .to_string()
            .contains("max_concurrent_decision_calls")
    );
}

#[test]
fn unknown_mode_is_a_start_error() {
    let mut config = params("");
    config.mode = LitellmParamsMode::Many(vec!["pre_call".to_owned(), "wrong".to_owned()]);
    let error = initialize_decision_model(&config, "guard").unwrap_err();
    assert_eq!(
        error.to_string(),
        "'wrong' is not a valid GuardrailEventHooks"
    );
}
