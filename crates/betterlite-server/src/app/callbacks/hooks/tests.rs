#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::registry::error::RegistryError;
use rstest::rstest;

use super::configured;
use crate::routes::tests::state_for;
use crate::state::ServerState;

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
}
