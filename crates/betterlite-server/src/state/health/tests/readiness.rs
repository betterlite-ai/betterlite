#![cfg(test)]

use std::collections::BTreeMap;

use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use indexmap::IndexMap;
use rstest::rstest;
use serde::Deserialize;
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;

use super::services::{config, get_health};
use crate::routes::tests::{router, state_for};

#[derive(Deserialize)]
struct Listing {
    #[serde(rename = "litellm._async_success_callback")]
    asynchronous_success: Vec<String>,
    #[serde(rename = "litellm._async_failure_callback")]
    asynchronous_failure: Vec<String>,
    #[serde(rename = "litellm._async_input_callback")]
    asynchronous_input: Vec<String>,
    all_litellm_callbacks: Vec<String>,
    num_callbacks: usize,
}

fn register_callbacks(registry: &mut CallbackRegistry) {
    let mut register = |name: &str, list| {
        let identity = CallbackIdentity {
            class_name: name.to_owned(),
            attributes: IndexMap::new(),
        };
        let registration = registry.register(identity, CallbackSink::Tracing, list);
        assert_eq!(registration, Registration::Registered);
    };
    register("test-input", CallbackList::Input);
    register("test-failure", CallbackList::Failure);
    register("test-success-first", CallbackList::Success);
    register("test-success-second", CallbackList::Success);
}

#[rstest]
#[case::settings("/settings")]
#[case::callbacks("/active/callbacks")]
#[tokio::test]
async fn readiness_lists_registered_callbacks_in_the_sync_and_async_phases(#[case] path: &str) {
    let state = state_for(&config(BTreeMap::new()));
    register_callbacks(&mut state.shared.callbacks.write().unwrap());
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let listing: Listing = serde_json::from_slice(&body).unwrap();
    assert_eq!(listing.asynchronous_input, ["test-input"]);
    assert_eq!(listing.asynchronous_failure, ["test-failure"]);
    assert_eq!(
        listing.asynchronous_success,
        ["test-success-first", "test-success-second"]
    );
    let callbacks: Vec<&str> = listing
        .all_litellm_callbacks
        .iter()
        .map(String::as_str)
        .filter(|name| name.starts_with("test-"))
        .collect();
    assert_eq!(
        callbacks,
        [
            "test-input",
            "test-failure",
            "test-success-first",
            "test-success-second",
            "test-success-first",
            "test-success-second",
            "test-failure",
            "test-input",
        ]
    );
    assert_eq!(listing.num_callbacks, listing.all_litellm_callbacks.len());
}

#[derive(Deserialize)]
struct LogDetails {
    log_level: String,
    is_detailed_debug: bool,
}

#[rstest]
#[case::info(Level::INFO, "INFO", false)]
#[case::debug(Level::DEBUG, "DEBUG", true)]
#[case::warn(Level::WARN, "WARNING", false)]
#[tokio::test]
async fn readiness_details_use_litellm_log_levels(
    #[case] level: Level,
    #[case] expected: &str,
    #[case] debug: bool,
) {
    let subscriber = fmt().with_max_level(level).finish();
    let _guard = set_default(subscriber);
    let state = state_for(&config(BTreeMap::new()));
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, "/health/readiness/details").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let details: LogDetails = serde_json::from_slice(&body).unwrap();
    assert_eq!(details.log_level, expected);
    assert_eq!(details.is_detailed_debug, debug);
}
