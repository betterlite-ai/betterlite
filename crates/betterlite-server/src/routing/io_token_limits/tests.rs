#![cfg(test)]

use super::token_attempt;
use crate::routes::tests::{empty_config, state_for};
use crate::server::steps::start_limits;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_state_store::test_support::FakeRedis;
use betterlite_router::routing_value_store::RouteKey;
use betterlite_tokenizer::count::runtime::runtime_counter;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;
use tokio::task::yield_now;
use tokio::time::{advance, resume, timeout};
use tokio_util::task::TaskTracker;

#[tokio::test(start_paused = true)]
async fn server_drains_shared_counters() {
    let redis = FakeRedis::try_start().await.unwrap();
    let mut config = empty_config();
    config.sections.routing_state.default_sync_interval = Duration::from_secs(60);
    config.sections.routing_state_store.redis_host = Some("127.0.0.1".to_owned());
    config.sections.routing_state_store.redis_port = Some(i64::from(redis.port()));
    config.sections.model_rate_limits.enforce_model_rate_limits = true;
    let state = state_for(&config);
    let tasks = TaskTracker::new();
    start_limits(&state, &tasks).await;
    let runtime = state.token_limits.as_ref().unwrap();
    let client = Arc::new(state.shared.client.clone());
    let counter =
        runtime_counter(&config, &client, &state.shared.model_cost.load().catalog).unwrap();
    drop(token_attempt(&state, Arc::new(counter)).unwrap());
    let (release, pending) = oneshot::channel();
    runtime.refunds.spawn(pending);
    yield_now().await;
    assert!(!runtime.refunds.is_closed());
    tasks.close();
    let wait = Duration::from_millis(150);
    timeout(wait, tasks.wait()).await.unwrap_err();
    assert!(runtime.refunds.is_closed());
    let counters = &runtime.counters;
    let ttl = Duration::from_secs(60);
    let write = counters.increment_window_value("usage", Decimal::ONE, ttl);
    write.await.unwrap();
    resume();
    release.send(()).unwrap();
    timeout(Duration::from_secs(3), tasks.wait()).await.unwrap();
    assert!(runtime.refunds.is_empty());
    let remote = runtime.io.remote.as_ref().unwrap();
    let key = RouteKey::parse("usage").unwrap();
    assert_eq!(remote.get_ttl(&key).await.unwrap().value, Some(60));
}

#[tokio::test(start_paused = true)]
async fn abandoned_startup_retires() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    start_limits(&state, &tasks).await;
    yield_now().await;
    drop(state);
    advance(Duration::from_secs(1)).await;
    yield_now().await;
    assert!(tasks.is_empty());
}

#[tokio::test]
async fn applied_cooldown_time_follows_the_installed_router() {
    let config = empty_config();
    let state = state_for(&config);
    let runtime = state.token_limits.as_ref().unwrap();
    let startup = Seconds(config.sections.cooldown_decisions.cooldown_time);
    assert_eq!(runtime.cooldowns.applied.cooldown_time(), startup);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    assert_eq!(runtime.cooldowns.applied.cooldown_time(), startup);
    let values = BTreeMap::from([(String::from("cooldown_time"), JsonValue::from(60_i64))]);
    let applied = AppliedSettings::from_values(&values).unwrap();
    *state.shared.router.get().unwrap().applied.write().unwrap() = Arc::new(applied);
    assert_eq!(runtime.cooldowns.applied.cooldown_time(), Seconds(60.0_f64));
}
