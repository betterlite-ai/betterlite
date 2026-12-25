use std::sync::{Arc, PoisonError};

use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;

use crate::api::anthropic_messages_routes::tests::support::config;
use crate::app::callbacks::prometheus_hook::router_events::{attach, register_fallback_observer};
use crate::routes::tests::state_for;
use crate::routing::fallback_observations::FallbackObservations;

#[rstest]
#[case::callbacks("litellm_settings:\n  callbacks: [prometheus]\n", 1)]
#[case::success_callback("litellm_settings:\n  success_callback: [prometheus]\n", 1)]
#[case::failure_callback_only("litellm_settings:\n  failure_callback: [prometheus]\n", 0)]
#[case::not_listed("litellm_settings:\n  callbacks: [pagerduty]\n", 0)]
#[tokio::test]
async fn a_listed_logger_watches_the_router_cooldowns_once(
    #[case] source: &str,
    #[case] attached: usize,
) {
    let state = state_for(&config(source));
    let runtime = state.token_limits.as_ref().unwrap();
    let count = || {
        runtime
            .cooldowns
            .observers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    };
    let before = count();
    attach(&state);
    attach(&state);
    assert_eq!(before.checked_add(attached), Some(count()));
}

// the fallback events reach the one shared hooks from any callback list, once
#[rstest]
#[case::callbacks("litellm_settings:\n  callbacks: [prometheus]\n", 1)]
#[case::success_callback("litellm_settings:\n  success_callback: [prometheus]\n", 1)]
#[case::failure_callback("litellm_settings:\n  failure_callback: [prometheus]\n", 1)]
#[case::every_list(
    "litellm_settings:\n  callbacks: [prometheus]\n  success_callback: [prometheus]\n  failure_callback: [prometheus]\n",
    1
)]
#[case::not_listed("litellm_settings:\n  callbacks: [pagerduty]\n", 0)]
#[tokio::test]
async fn a_listed_logger_observes_the_router_fallbacks_once(
    #[case] source: &str,
    #[case] registered: usize,
) {
    let state = state_for(&config(source));
    let mut observations = FallbackObservations {
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        observers: Vec::new(),
    };
    register_fallback_observer(&state, &mut observations);
    register_fallback_observer(&state, &mut observations);
    assert_eq!(observations.observers.len(), registered);
}
