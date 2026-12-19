#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_context::local_ttl_cache::dual::Ttl;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};
use tower::ServiceExt as _;

use super::Shared;
use crate::routes::chat::streaming::ChatCalls;
use crate::routes::guarded;
use crate::server::chat_setup::chat_executor;
use crate::server::parallel_limiter::port_inputs;
use crate::server::shared_state::shared_from_process;
use crate::state::ServerState;
use crate::state::logging_wiring;

fn config_for(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap()
}

fn shared_for(config: &Config) -> Arc<Shared> {
    let environment = BTreeMap::new();
    let chat = chat_executor(config, &environment, StdRng::seed_from_u64(1)).unwrap();
    shared_from_process(config, &chat, Arc::new(PythonHooks::new(None))).unwrap()
}

fn held_request_application(
    config: &Config,
    shared: &Arc<Shared>,
) -> (Router, Arc<Notify>, Arc<Notify>) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let handler_started = Arc::clone(&started);
    let handler_release = Arc::clone(&release);
    let route = Router::new().route(
        "/hold",
        get(move || {
            let started_signal = Arc::clone(&handler_started);
            let release_signal = Arc::clone(&handler_release);
            async move {
                started_signal.notify_one();
                release_signal.notified().await;
                "ok"
            }
        }),
    );
    (guarded(route, config, shared), started, release)
}

#[tokio::test]
async fn shared_from_process_puts_one_assembler_and_the_chat_client() {
    let config = config_for("");
    let environment = BTreeMap::new();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let hooks = Arc::new(PythonHooks::new(None));
    let shared = shared_from_process(&config, &chat, Arc::clone(&hooks)).unwrap();
    assert_eq!(Arc::strong_count(&shared.stream_assembler), 1);
    assert!(Arc::ptr_eq(&shared.python_hooks, &hooks));
    assert!(Arc::ptr_eq(&shared.http.policy, &chat.client.policy));
    assert!(Arc::ptr_eq(
        &shared.http.deployments,
        &chat.client.deployments
    ));
    assert!(Arc::ptr_eq(&shared.http.policy, &shared.client.policy));
    assert_eq!(shared.http.network_mock, chat.client.network_mock);
    assert!(shared.http.tracker.close());
    assert!(chat.client.tracker.is_closed());
}

#[tokio::test]
async fn shared_guarded_layers_register_in_shared_registry() {
    let config = config_for(
        "general_settings:\n  max_in_flight_requests_per_worker: 1\n  max_queued_requests_per_worker: 0\n",
    );
    let shared = shared_for(&config);
    let stacked = Router::new().route("/probe", get(|| async { "ok" }));
    let application = guarded(stacked, &config, &shared);
    let response = application
        .oneshot(Request::get("/probe").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    assert!(
        shared
            .prometheus_registry
            .get("litellm_in_flight_requests")
            .is_some()
    );
    assert!(
        shared
            .prometheus_registry
            .get("litellm_admission_admitted_requests")
            .is_some()
    );
    assert!(
        shared
            .prometheus_registry
            .get("litellm_admission_queued_requests")
            .is_some()
    );
    assert!(
        shared
            .prometheus_registry
            .get("litellm_admission_rejected_requests_total")
            .is_some()
    );
}

#[tokio::test]
async fn shared_held_request_counts_in_shutdown_drain() {
    let config = config_for("");
    let shared = shared_for(&config);
    let (application, started, release) = held_request_application(&config, &shared);
    let request = Request::get("/hold").body(Body::empty()).unwrap();
    let mut serving = JoinSet::new();
    serving.spawn(async move { application.oneshot(request).await });
    timeout(Duration::from_secs(30), started.notified())
        .await
        .unwrap();
    let drained = shared
        .shutdown
        .wait_for_drain(Some(Duration::ZERO), false)
        .await;
    assert_eq!(drained, 1);
    assert_eq!(shared.in_flight.stats().current, 1);
    release.notify_one();
    let response = serving.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    assert_eq!(shared.in_flight.stats().current, 0);
}

#[tokio::test(start_paused = true)]
async fn shared_configured_graceful_timeout_governs_drain() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("GRACEFUL_SHUTDOWN_TIMEOUT".to_owned(), "2".to_owned())]),
    }
    .load("")
    .unwrap();
    let environment = BTreeMap::new();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let (application, started, release) = held_request_application(&config, &shared);
    let request = Request::get("/hold").body(Body::empty()).unwrap();
    let mut serving = JoinSet::new();
    serving.spawn(async move { application.oneshot(request).await });
    timeout(Duration::from_secs(30), started.notified())
        .await
        .unwrap();
    assert_eq!(shared.in_flight.stats().current, 1);
    let begun = Instant::now();
    let drained = shared.shutdown.wait_for_drain(None, false).await;
    assert_eq!(drained, 0);
    assert_eq!(begun.elapsed(), Duration::from_secs(2));
    assert_eq!(shared.in_flight.stats().current, 1);
    release.notify_one();
    let response = serving.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    assert_eq!(shared.in_flight.stats().current, 0);
}

#[tokio::test]
async fn shared_logging_slot_builds_wiring_over_the_shared_assembler() {
    let config = config_for("");
    let environment = BTreeMap::new();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(chat),
        Arc::clone(&shared),
    ));
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    assert!(Arc::ptr_eq(
        &wiring.success.stream_assembler,
        &shared.stream_assembler
    ));
    let stored = logging_wiring::Slot::wiring(&state).unwrap();
    assert!(Arc::ptr_eq(&wiring, &stored));
    wiring.pipeline.stop().await;
}

#[tokio::test]
async fn parallel_limiter_inputs_share_the_tool_calls_cache() {
    let config = config_for("");
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let executor = Arc::new(chat);
    let state = Arc::new(ServerState::new(&config, Arc::clone(&executor), shared));
    let calls = ChatCalls::new(&config, executor, &state).unwrap();
    let inputs = port_inputs(&state, &calls.counter).unwrap();
    assert!(Arc::ptr_eq(
        &inputs.responses_cache,
        &state.shared.tool_calls
    ));
}

#[tokio::test]
async fn tool_calls_cache_reads_wall_time() {
    let shared = shared_for(&config_for(""));
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    shared
        .tool_calls
        .set("probe", CacheValue::Integer(1_i64), Ttl::Absent);
    let entries = shared.tool_calls.memory.lock().unwrap().ttl_entries();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert_eq!(entries.len(), 1);
    let (key, expiry) = &entries[0];
    assert_eq!(key.as_str(), "probe");
    assert!(
        (before + 600.0_f64..=after + 600.0_f64).contains(expiry),
        "expiry {expiry} is outside [{before}, {after}] plus 600s"
    );
}
