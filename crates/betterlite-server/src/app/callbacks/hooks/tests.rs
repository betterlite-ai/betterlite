#![cfg(test)]

mod batch_redis;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::registry::error::RegistryError;
use rstest::rstest;

use super::configured;
use crate::app::callbacks::start;
use crate::app::tests::started_state;
use crate::proxy_logging::state::callbacks::get_proxy_hook;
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

#[rstest]
#[case::dynamic_rate_limiter("dynamic_rate_limiter")]
#[case::dynamic_rate_limiter_v3("dynamic_rate_limiter_v3")]
#[case::anthropic_cache_control_hook("anthropic_cache_control_hook")]
#[case::vector_store_pre_call_hook("vector_store_pre_call_hook")]
#[tokio::test]
async fn a_configured_hook_without_a_built_arm_stops_startup_naming_it(#[case] hook: &str) {
    let state = state_with(&format!(
        "litellm_settings:\n  callbacks: [prometheus, {hook}, dynamic_rate_limiter]\n"
    ));
    let Err(RegistryError::UnavailableAdapter { name }) = configured(&state) else {
        panic!("the hook name has no built arm");
    };
    assert_eq!(name, hook);
}

#[rstest]
#[case::no_callbacks("")]
#[case::logger_names_only("litellm_settings:\n  callbacks: [prometheus, pagerduty]\n")]
#[case::hook_name_in_success_callback(
    "litellm_settings:\n  success_callback: [dynamic_rate_limiter]\n"
)]
#[tokio::test]
async fn callbacks_without_hook_names_give_no_hooks(#[case] source: &str) {
    assert!(configured(&state_with(source)).unwrap().is_empty());
}

#[tokio::test]
async fn sdk_interceptions_skip_hooks() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [compression_interception, code_interpreter_interception, websearch_interception]\n",
    );
    assert!(configured(&state).unwrap().is_empty());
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
