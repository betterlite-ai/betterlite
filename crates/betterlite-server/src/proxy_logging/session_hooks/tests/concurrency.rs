use std::future::{pending, ready};
use std::pin::pin;
use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_redis_fixture::server::RedisFixture;
use futures_util::FutureExt as _;
use tokio::sync::Barrier;
use tokio::task::JoinSet;

use super::super::SessionHooks;
use super::support::{
    BUDGET_AGENT, ClosedGate, environment, logger_event, memory_usage, redis_with, session_agent,
    success_call_with,
};
use super::{agent_hooks, assert_budget_rejected, assert_memory_text, attach_hooks, spend_key};

async fn charge_eight_concurrently(hooks: &Arc<SessionHooks>) {
    let barrier = Arc::new(Barrier::new(8_usize));
    let mut tasks = JoinSet::new();
    for _ in 0..8_usize {
        let task_hooks = Arc::clone(hooks);
        let task_barrier = Arc::clone(&barrier);
        tasks.spawn(async move {
            let _entered = task_barrier.wait().await;
            let params = r#"{"metadata":{"session_id":"session-1","agent_id":"agent-1"}}"#;
            task_hooks
                .session_budget
                .async_log_success_call(logger_event("0.6"), success_call_with(params))
                .await
        });
    }
    while let Some(joined) = tasks.join_next().await {
        joined
            .expect("the charging task")
            .expect("the success callback log");
    }
}

async fn assert_charged_four_eighty(hooks: &SessionHooks, cache: &Arc<DualCache<LocalMemoryOps>>) {
    assert_memory_text(cache, &spend_key("session-1"), "4.8").await;
    assert_budget_rejected(
        hooks,
        &session_agent("agent-1"),
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $4.8000, max_budget_per_session: $1.00.",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_hooks_budget_serializes_concurrent_local_charges() {
    let (cache, hook_set) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let hooks = Arc::new(hook_set);
    charge_eight_concurrently(&hooks).await;
    assert_charged_four_eighty(hooks.as_ref(), &cache).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_hooks_budget_serializes_concurrent_fallback_charges() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let closed = redis_with(&fixture, Arc::new(ClosedGate)).await;
    let cache = memory_usage();
    let hooks = Arc::new(attach_hooks(
        &cache,
        &closed,
        None,
        SensitiveRoutingSettings::default(),
    ));
    charge_eight_concurrently(&hooks).await;
    assert_charged_four_eighty(hooks.as_ref(), &cache).await;
}

#[test]
fn session_hooks_pending_charge_releases_the_local_lock() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let port = &hooks.session_budget.handler.cache;
    let mut waiting = pin!(port.charge(async {
        let _busy = port.local_lock.try_lock().expect_err("serialized update");
        pending::<()>().await;
    }));
    assert!(waiting.as_mut().now_or_never().is_none());
    let guard = port
        .local_lock
        .try_lock()
        .expect("lock released between polls");
    assert!(waiting.as_mut().now_or_never().is_none());
    drop(guard);
    assert!(waiting.as_mut().now_or_never().is_none());
}

#[test]
fn session_hooks_contended_charge_yields_and_resumes() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let port = &hooks.session_budget.handler.cache;
    let guard = port.local_lock.try_lock().expect("uncontended");
    let mut waiting = pin!(port.charge(ready(())));
    assert!(waiting.as_mut().now_or_never().is_none());
    drop(guard);
    assert_eq!(waiting.as_mut().now_or_never(), Some(()));
}
