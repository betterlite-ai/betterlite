use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_router::least_busy::SharedCounts;
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::routing_state_store::test_support::FakeRedis;
use futures_util::FutureExt as _;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::yield_now;
use tokio::time::{Instant, timeout};

use super::{
    DEPLOYMENT, GROUP, Outcome, ROUTED, finish, hooks, in_flight, least_busy, logged, routed,
};
use crate::app::inference::router_completion::tests::startup::loaded_state;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routing::router_core::strategy_state::loggers::SelectorLoggers;
use crate::routing::router_core::strategy_state::loggers::least_busy::{InputHooks, MAX_PENDING};
use crate::routing::router_core::strategy_state::tests::strategy_config;

#[rstest]
#[case::success(Outcome::AsyncSuccess)]
#[case::failure(Outcome::AsyncFailure)]
#[case::sync_success(Outcome::SyncSuccess)]
#[case::sync_failure(Outcome::SyncFailure)]
#[tokio::test]
async fn least_busy_counts_both_tiers_and_drains_shared_writes(#[case] outcome: Outcome) {
    let redis = FakeRedis::try_start().await.unwrap();
    let settings = format!("  redis_host: 127.0.0.1\n  redis_port: {}\n", redis.port());
    let logger = least_busy(&strategy_config("least-busy", &settings));
    let pre = hooks(&logger, true);
    pre.log_pre_api_call(&routed(ROUTED));
    assert_eq!(in_flight(&logger), Some(1));
    logger.tracker.close();
    logger.tracker.wait().await;
    let keys = [request_count_key(GROUP, DEPLOYMENT).unwrap()];
    let held = logger.service.shared_counts(&keys).await;
    assert!(matches!(held, SharedCounts::Values(counts) if counts == [Some(1)]));
    logger.tracker.reopen();
    finish(&logger, outcome, logged("acompletion", DEPLOYMENT, 1)).await;
    assert_eq!(in_flight(&logger), Some(0));
    logger.tracker.close();
    logger.tracker.wait().await;
    let released = logger.service.shared_counts(&keys).await;
    assert!(matches!(released, SharedCounts::Values(counts) if counts == [Some(0)]));
}

#[tokio::test]
async fn least_busy_redis_failure_leaves_the_local_count_usable() {
    let redis = FakeRedis::try_start().await.unwrap();
    let settings = format!("  redis_host: 127.0.0.1\n  redis_port: {}\n", redis.port());
    let logger = least_busy(&strategy_config("least-busy", &settings));
    redis.set_down(true);
    hooks(&logger, true).log_pre_api_call(&routed(ROUTED));
    logger.tracker.close();
    logger.tracker.wait().await;
    assert_eq!(in_flight(&logger), Some(1));
    finish(
        &logger,
        Outcome::AsyncFailure,
        logged("acompletion", DEPLOYMENT, 1),
    )
    .await;
    assert_eq!(in_flight(&logger), Some(0));
}

// A current-thread runtime cannot start the worker until both hooks have run and the test yields.
#[rstest]
#[case::success(Outcome::AsyncSuccess)]
#[case::failure(Outcome::AsyncFailure)]
#[case::sync_success(Outcome::SyncSuccess)]
#[case::sync_failure(Outcome::SyncFailure)]
#[tokio::test]
async fn least_busy_redis_release_waits_for_the_queued_increment(#[case] outcome: Outcome) {
    let redis = FakeRedis::try_start().await.unwrap();
    let settings = format!("  redis_host: 127.0.0.1\n  redis_port: {}\n", redis.port());
    let state = loaded_state(&strategy_config("least-busy", &settings), &BTreeMap::new());
    let mut loggers = SelectorLoggers::of_server(&state);
    loggers.register(&mut state.shared.callbacks.write().unwrap());
    let logger = loggers.least_busy.as_ref().unwrap();
    let keys = [request_count_key(GROUP, DEPLOYMENT).unwrap()];
    InputHooks::of_server(&state).log_pre_api_call(&routed(ROUTED));
    assert_eq!(in_flight(logger), Some(1));
    let mut release = Box::pin(finish(
        logger,
        outcome,
        logged("acompletion", DEPLOYMENT, 1),
    ));
    let pending = release.as_mut().now_or_never().is_none();
    assert_eq!(
        pending,
        matches!(outcome, Outcome::AsyncSuccess | Outcome::AsyncFailure)
    );
    assert_eq!(in_flight(logger), Some(0));
    {
        let queue = logger.writes.lock().unwrap();
        assert_eq!(
            queue.as_ref().unwrap().capacity(),
            MAX_PENDING.saturating_sub(2)
        );
    }
    if pending {
        release.await;
    }
    drain_tasks(&state).await;
    let released = logger.service.shared_counts(&keys).await;
    assert!(matches!(released, SharedCounts::Values(counts) if counts == [Some(0)]));
    assert!(logger.writes.lock().unwrap().is_none());
}

fn queue_calls(pre: &InputHooks, count: usize) {
    let request = routed(ROUTED);
    for _call in 0..count {
        pre.log_pre_api_call(&request);
    }
}

#[tokio::test]
async fn least_busy_saturation_bounds_tasks_and_keeps_counting_locally() {
    let redis = FakeRedis::try_start().await.unwrap();
    let settings = format!("  redis_host: 127.0.0.1\n  redis_port: {}\n", redis.port());
    let logger = least_busy(&strategy_config("least-busy", &settings));
    let pre = hooks(&logger, true);
    queue_calls(&pre, MAX_PENDING);
    assert_eq!(
        logger.writes.lock().unwrap().as_ref().unwrap().capacity(),
        0
    );
    pre.log_pre_api_call(&routed(ROUTED));
    assert_eq!(logger.tracker.len(), 1);
    let admitted = i64::try_from(MAX_PENDING).unwrap();
    assert_eq!(in_flight(&logger), Some(admitted.saturating_add(1)));
    logger.tracker.close();
    logger.tracker.wait().await;
    let keys = [request_count_key(GROUP, DEPLOYMENT).unwrap()];
    let held = logger.service.shared_counts(&keys).await;
    assert!(matches!(held, SharedCounts::Values(counts) if counts == [Some(admitted)]));
}

#[tokio::test]
async fn least_busy_restarts_a_closed_queue_and_drains_a_cancelled_release() {
    let redis = FakeRedis::try_start().await.unwrap();
    let settings = format!("  redis_host: 127.0.0.1\n  redis_port: {}\n", redis.port());
    let logger = least_busy(&strategy_config("least-busy", &settings));
    let (sender, receiver) = mpsc::channel(1);
    drop(receiver);
    *logger.writes.lock().unwrap() = Some(sender);
    hooks(&logger, true).log_pre_api_call(&routed(ROUTED));
    let event = logged("acompletion", DEPLOYMENT, 1);
    assert!(
        logger
            .async_log_failure_event(event)
            .now_or_never()
            .is_none()
    );
    assert_eq!(in_flight(&logger), Some(0));
    logger.tracker.close();
    logger.tracker.wait().await;
    let keys = [request_count_key(GROUP, DEPLOYMENT).unwrap()];
    let released = logger.service.shared_counts(&keys).await;
    assert!(matches!(released, SharedCounts::Values(counts) if counts == [Some(0)]));
    assert!(logger.writes.lock().unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn least_busy_stalled_redis_bounds_the_whole_drain() {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let settings = format!(
        "  redis_host: 127.0.0.1\n  redis_port: {port}\n  cache_kwargs: {{socket_timeout: 60}}\n"
    );
    let logger = least_busy(&strategy_config("least-busy", &settings));
    queue_calls(&hooks(&logger, true), 3);
    logger.tracker.close();
    yield_now().await;
    timeout(Duration::from_secs(6), logger.tracker.wait())
        .await
        .unwrap();
    assert_eq!(in_flight(&logger), Some(3));
    assert!(logger.writes.lock().unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn least_busy_times_out_a_missing_receipt_without_cancelling_the_write() {
    let logger = least_busy(&strategy_config(
        "least-busy",
        "  redis_host: 127.0.0.1\n  redis_port: 6379\n",
    ));
    let (sender, mut receiver) = mpsc::channel(1);
    *logger.writes.lock().unwrap() = Some(sender);
    let start = Instant::now();
    finish(
        &logger,
        Outcome::AsyncFailure,
        logged("acompletion", DEPLOYMENT, 1),
    )
    .await;
    assert!(start.elapsed() >= Duration::from_secs(5));
    assert!(start.elapsed() < Duration::from_secs(6));
    let _queued = receiver.try_recv().unwrap();
}
