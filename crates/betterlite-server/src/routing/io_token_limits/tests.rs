#![cfg(test)]

use super::token_attempt;
use crate::routes::tests::{empty_config, state_for};
use crate::state::audit_sink::Slot;
use betterlite_tokenizer::count::runtime::runtime_counter;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::yield_now;
use tokio::time::{advance, timeout};
use tokio_util::task::TaskTracker;

#[tokio::test(start_paused = true)]
async fn server_drains_shared_counters() {
    let mut config = empty_config();
    config.sections.model_rate_limits.enforce_model_rate_limits = true;
    let state = state_for(&config);
    let tasks = TaskTracker::new();
    Slot::install(&state, &tasks).await;
    let runtime = state.token_limits.as_ref().unwrap();
    let client = Arc::new(state.shared.client.clone());
    let counter = runtime_counter(&config, &client, &state.shared.bundled_catalog).unwrap();
    drop(token_attempt(&state, Arc::new(counter)).unwrap());
    let counters = &runtime.counters;
    counters.increment_successes_for_minute("model").unwrap();
    assert_eq!(counters.successes_for_minute("model"), 1);
    yield_now().await;
    assert!(!runtime.refunds.is_closed());
    assert!(!tasks.is_empty());
    tasks.close();
    timeout(Duration::from_secs(1), tasks.wait()).await.unwrap();
    assert!(runtime.refunds.is_closed());
}

#[tokio::test(start_paused = true)]
async fn abandoned_startup_retires() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    Slot::install(&state, &tasks).await;
    yield_now().await;
    drop(state);
    advance(Duration::from_secs(1)).await;
    yield_now().await;
    assert!(tasks.is_empty());
}
