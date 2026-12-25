#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;

use super::span_effects;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn a_listed_otel_callback_gives_the_toolset_routes_span_hooks() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load("litellm_settings:\n  callbacks: [\"otel\"]\n")
        .unwrap();
    let effects = span_effects(&state_for(&config));
    assert!(effects.hooks.is_some());
    assert!(!effects.otel_v2_enabled);
}

#[tokio::test]
async fn without_an_otel_callback_the_toolset_routes_send_no_span() {
    let effects = span_effects(&state_for(&empty_config()));
    assert!(effects.hooks.is_none());
    assert!(!effects.otel_v2_enabled);
}
