#![cfg(test)]

mod batch_redis;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::registry::error::RegistryError;
use rstest::rstest;

use super::names::HookName;
use super::{NamedHook, configured, hook_for};
use crate::app::callbacks::start;
use crate::app::tests::started_state;
use crate::proxy_logging::state::callbacks::get_proxy_hook;
use crate::proxy_logging::testing::stub_callback;
use crate::routes::tests::{empty_config, state_for};
use crate::state::sdk_callbacks::names::InterceptionName;
use crate::state::sdk_callbacks::tests::entry;
use crate::state::{ServerState, logging_wiring};

fn state_with(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

fn configured_hooks(state: &ServerState) -> Result<Vec<NamedHook>, RegistryError> {
    configured(&state.config, &mut |name, args| hook_for(name, args, state))
}

// every hook builds as a stub named after it, and each build is recorded with its args as JSON
fn stub_hooks(source: &str) -> (Vec<NamedHook>, Vec<(HookName, String)>) {
    let state = state_with(source);
    let mut builds = Vec::new();
    let hooks = configured(&state.config, &mut |name, args| {
        builds.push((name, serde_json::to_string(&args).unwrap()));
        Ok(Some(stub_callback(<&str>::from(name))))
    })
    .unwrap();
    (hooks, builds)
}

#[rstest]
#[case::dynamic_rate_limiter("dynamic_rate_limiter")]
#[case::dynamic_rate_limiter_v3("dynamic_rate_limiter_v3")]
#[case::vector_store_pre_call_hook("vector_store_pre_call_hook")]
#[tokio::test]
async fn a_configured_hook_without_a_built_arm_stops_startup_naming_it(#[case] hook: &str) {
    let state = state_with(&format!(
        "litellm_settings:\n  callbacks: [prometheus, {hook}, dynamic_rate_limiter]\n"
    ));
    let Err(RegistryError::UnavailableAdapter { name }) = configured_hooks(&state) else {
        panic!("the hook name has no built arm");
    };
    assert_eq!(name, hook);
}

#[rstest]
#[case::no_callbacks("")]
#[case::logger_names_only("litellm_settings:\n  callbacks: [pagerduty]\n")]
#[case::hook_name_in_success_callback(
    "litellm_settings:\n  success_callback: [dynamic_rate_limiter]\n"
)]
#[tokio::test]
async fn callbacks_without_hook_names_give_no_hooks(#[case] source: &str) {
    assert!(configured_hooks(&state_with(source)).unwrap().is_empty());
}

#[tokio::test]
async fn sdk_interceptions_skip_hooks() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [compression_interception, code_interpreter_interception, websearch_interception]\n",
    );
    assert!(configured_hooks(&state).unwrap().is_empty());
    let interceptions: Vec<_> = state
        .config
        .sections
        .callback_settings
        .callbacks
        .iter()
        .filter_map(|name| InterceptionName::from_name(name))
        .collect();
    assert_eq!(
        interceptions,
        [
            InterceptionName::Compression,
            InterceptionName::CodeInterpreter,
            InterceptionName::Websearch,
        ]
    );
}

#[tokio::test]
async fn sdk_start_replaces_prior_hooks() {
    let state = started_state(&empty_config()).await;
    let slot = &state.sdk_callbacks;
    slot.replace("first", Some(entry("first"))).unwrap();
    assert!(slot.contains("first").unwrap());
    slot.replace("second", Some(entry("second"))).unwrap();
    let previous = slot.snapshot().unwrap();

    start(&state).await.unwrap();

    assert!(get_proxy_hook(&state.shared.proxy_logging, "parallel_request_limiter").is_some());
    assert!(!slot.contains("first").unwrap());
    assert!(slot.snapshot().unwrap().names().is_empty());
    assert_eq!(previous.names(), ["first", "second"]);
    assert_eq!(previous.deployment_hooks().len(), 2);
    assert_eq!(previous.agentic_callbacks().len(), 2);
    assert_eq!(previous.pre_request_hooks().len(), 2);
    assert_eq!(previous.search_short_circuits().len(), 2);
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

const LAKERA_BOTH: &str = "callback_settings:\n  lakera_prompt_injection:\n    api_key: sk-configured\n    category_thresholds:\n      jailbreak: 0.5\nlitellm_settings:\n  callbacks: [lakera_prompt_injection]\n  guardrails:\n    - injection:\n        callbacks: [lakera_prompt_injection]\n        default_on: true\n        callback_args:\n          lakera_prompt_injection:\n            api_key: sk-legacy\n";
const LIMITER_BOTH: &str = "litellm_settings:\n  callbacks: [dynamic_rate_limiter]\n  guardrails:\n    - limits:\n        callbacks: [dynamic_rate_limiter]\n        default_on: true\n";
const LIMITER_LEGACY: &str = "litellm_settings:\n  guardrails:\n    - limits:\n        callbacks: [dynamic_rate_limiter]\n        default_on: true\n";
const NOT_DEFAULT_ON: &str = "litellm_settings:\n  guardrails:\n    - injection:\n        callbacks: [lakera_prompt_injection]\n        callback_args:\n          lakera_prompt_injection:\n            api_key: sk-legacy\n";
const ARGS_FROM_ANOTHER_ITEM: &str = "litellm_settings:\n  guardrails:\n    - keys:\n        callbacks: [aporia_prompt_injection]\n        callback_args:\n          lakera_prompt_injection:\n            api_key: sk-other\n    - injection:\n        callbacks: [lakera_prompt_injection]\n        default_on: true\n";
const LOGGING_ONLY_PRESIDIO: &str = "litellm_settings:\n  guardrails:\n    - pii:\n        callbacks: [presidio]\n        default_on: true\n        logging_only: true\n        callback_args:\n          presidio:\n            language: en\n";
const LEGACY_LOGGERS: &str = "litellm_settings:\n  guardrails:\n    - logs:\n        callbacks: [prometheus, websearch_interception]\n        default_on: true\n";
const PROMETHEUS_BOTH: &str = "litellm_settings:\n  callbacks: [prometheus]\n  guardrails:\n    - logs:\n        callbacks: [prometheus]\n        default_on: true\n";
const TWICE_IN_CALLBACKS: &str = "litellm_settings:\n  callbacks: [presidio, pagerduty, presidio]\n  guardrails:\n    - pii:\n        callbacks: [presidio]\n        default_on: true\n";

#[rstest]
#[case::detect_prompt_injection("detect_prompt_injection")]
#[case::azure_content_safety("azure_content_safety")]
#[case::lakera_prompt_injection("lakera_prompt_injection")]
#[case::aporia_prompt_injection("aporia_prompt_injection")]
#[case::presidio("presidio")]
#[tokio::test]
async fn hook_without_a_builder_stops_startup_naming_it(#[case] hook: &str) {
    let state = state_with(&format!(
        "litellm_settings:\n  callbacks: [prometheus, {hook}]\n"
    ));
    let Err(RegistryError::UnavailableAdapter { name }) = configured_hooks(&state) else {
        panic!("the hook name has no builder yet");
    };
    assert_eq!(name, hook);
}

#[rstest]
#[case::lakera_in_both_builds_twice_configured_first(LAKERA_BOTH, &[
    ("lakera_prompt_injection", r#"{"api_key":"sk-configured","category_thresholds":{"jailbreak":0.5}}"#),
    ("lakera_prompt_injection", r#"{"api_key":"sk-legacy"}"#),
])]
#[case::limiter_in_both_builds_once(LIMITER_BOTH, &[("dynamic_rate_limiter", "null")])]
#[case::limiter_only_in_legacy_builds_there(LIMITER_LEGACY, &[("dynamic_rate_limiter", "null")])]
#[case::not_default_on_adds_nothing(NOT_DEFAULT_ON, &[])]
#[case::args_of_an_item_that_is_not_default_on(ARGS_FROM_ANOTHER_ITEM, &[
    ("lakera_prompt_injection", r#"{"api_key":"sk-other"}"#),
])]
#[case::logging_only_presidio_carries_the_flag(LOGGING_ONLY_PRESIDIO, &[
    ("presidio", r#"{"logging_only":true}"#),
])]
#[case::prometheus_builds_and_interceptions_do_not(LEGACY_LOGGERS, &[("prometheus", "null")])]
#[case::prometheus_in_both_builds_once(PROMETHEUS_BOTH, &[("prometheus", "null")])]
#[tokio::test]
async fn legacy_hooks_follow_the_configured_ones(
    #[case] source: &str,
    #[case] expected: &[(&str, &str)],
) {
    let (hooks, builds) = stub_hooks(source);
    let names: Vec<&str> = hooks.iter().map(|(name, _)| name.as_str()).collect();
    let built: Vec<(&str, &str)> = builds
        .iter()
        .map(|(hook, args)| (<&str>::from(hook), args.as_str()))
        .collect();
    let expected_names: Vec<&str> = expected.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, expected_names);
    assert_eq!(built, expected);
}

#[tokio::test]
async fn hook_listed_twice_shares_one_arc() {
    let (hooks, builds) = stub_hooks(TWICE_IN_CALLBACKS);
    assert_eq!(builds.len(), 2);
    let [(first, listed), (second, again), (third, legacy)] = hooks.as_slice() else {
        panic!("two configured positions and one legacy hook");
    };
    assert_eq!([first, second, third], ["presidio"; 3]);
    assert!(Arc::ptr_eq(listed, again));
    assert!(!Arc::ptr_eq(listed, legacy));
}

#[rstest]
#[case::listed_in_callbacks(
    "litellm_settings:\n  callbacks: [pagerduty, anthropic_cache_control_hook]\n"
)]
#[case::listed_by_a_legacy_guardrail(
    "litellm_settings:\n  guardrails:\n    - cache:\n        callbacks: [anthropic_cache_control_hook]\n        default_on: true\n"
)]
#[tokio::test]
async fn the_cache_control_hook_registers_no_proxy_hook(#[case] source: &str) {
    assert!(configured_hooks(&state_with(source)).unwrap().is_empty());
}

#[tokio::test]
async fn a_name_without_a_proxy_hook_is_left_out_and_built_once() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [anthropic_cache_control_hook, presidio, anthropic_cache_control_hook]\n",
    );
    let mut builds = Vec::new();
    let hooks = configured(&state.config, &mut |name, _args| {
        builds.push(name);
        if name == HookName::AnthropicCacheControlHook {
            Ok(None)
        } else {
            Ok(Some(stub_callback(<&str>::from(name))))
        }
    })
    .unwrap();
    let names: Vec<&str> = hooks.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["presidio"]);
    assert_eq!(
        builds,
        [HookName::AnthropicCacheControlHook, HookName::Presidio]
    );
}

#[tokio::test]
async fn startup_passes_with_the_cache_control_hook_in_callbacks() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  callbacks: [anthropic_cache_control_hook]\n")
    .unwrap();
    let state = started_state(&config).await;
    assert!(get_proxy_hook(&state.shared.proxy_logging, "anthropic_cache_control_hook").is_none());
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}
