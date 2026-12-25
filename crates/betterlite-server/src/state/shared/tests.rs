#![cfg(test)]

use std::collections::BTreeMap;
use std::fs::read_to_string;
use std::io::Error;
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
use betterlite_core::api::responses_tool_results::caller_store::ToolCallCaller;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks as _;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tempfile::NamedTempFile;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::subscriber::with_default;

use super::{CacheEvents, Shared, offline};
use crate::proxy_logging::state::callbacks::callbacks;
use crate::routes::chat::streaming::ChatCalls;
use crate::routes::guarded;
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::parallel_limiter::port_inputs;
use crate::server::shared_state::{shared_from_process, shared_from_startup};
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
    let view = shared
        .tool_calls
        .for_caller(&ToolCallCaller::Unauthenticated);
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    view.set("probe", CacheValue::Integer(1_i64), Ttl::Absent);
    let entries = view.memory.lock().unwrap().ttl_entries();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert_eq!(entries.len(), 1);
    let (key, expiry) = &entries[0];
    assert_eq!(key.as_str(), "4:open0:probe");
    assert!(
        (before + 600.0_f64..=after + 600.0_f64).contains(expiry),
        "expiry {expiry} is outside [{before}, {after}] plus 600s"
    );
}

async fn from_outputs(outputs: StartupOutputs) -> Arc<Shared> {
    let chat = chat_executor(
        &config_for("{}"),
        &BTreeMap::new(),
        StdRng::seed_from_u64(2),
    )
    .unwrap();
    shared_from_startup(&chat, outputs, &TaskTracker::new(), false)
        .await
        .unwrap()
}

#[tokio::test]
async fn shared_classes_keep_outputs() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let runtime = Arc::clone(&outputs.guardrails.runtime);
    let list = Arc::clone(&outputs.guardrails.router_list);
    let classes = Arc::clone(&outputs.guardrails.classes);
    let policies = Arc::clone(&outputs.policies.policies);
    let attachments = Arc::clone(&outputs.policies.attachments);
    let shared = from_outputs(outputs).await;
    assert!(Arc::ptr_eq(&runtime, &shared.guardrails.runtime));
    assert!(Arc::ptr_eq(&list, &shared.guardrails.router_list));
    assert!(Arc::ptr_eq(&classes, &shared.guardrails.classes));
    assert!(Arc::ptr_eq(&policies, &shared.policy_registry));
    assert!(Arc::ptr_eq(&attachments, &shared.attachment_registry));
    assert!(list.is_empty());
    assert!(classes.callbacks().callbacks().await.is_empty());
    let config = config_for(
        "guardrails:\n  - guardrail_name: tools\n    litellm_params: {guardrail: tool_policy, mode: pre_call}\n",
    );
    let entries = start_from_config(&runtime, &config.sections.guardrail_params)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    let held = classes.callbacks().callbacks().await;
    assert_eq!(held.len(), 1);
    let logged = callbacks(&shared.proxy_logging).await;
    assert!(logged.iter().any(|entry| Arc::ptr_eq(entry, &held[0])));
}

#[tokio::test]
async fn shared_mcp_registry_is_the_startup_registry() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let registry = Arc::clone(&outputs.mcp_registry);
    let shared = from_outputs(outputs).await;
    assert!(Arc::ptr_eq(&registry, &shared.mcp_registry));
}

#[tokio::test]
async fn shared_tool_calls_keep_the_startup_store() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let store = Arc::clone(&outputs.tool_calls);
    let shared = from_outputs(outputs).await;
    assert!(Arc::ptr_eq(&store, &shared.tool_calls));
}

#[tokio::test]
async fn shared_vector_stores_keep_the_startup_registries() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let vector_stores = Arc::clone(&outputs.vector_stores);
    let shared = from_outputs(outputs).await;
    assert!(Arc::ptr_eq(&vector_stores, &shared.vector_stores));
    assert!(shared.vector_stores.stores.read().unwrap().is_none());
    assert!(shared.vector_stores.indexes.read().unwrap().is_none());
}

#[tokio::test]
async fn shared_tool_calls_offline_ports_read_the_startup_store() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let chat = chat_executor(
        &config_for("{}"),
        &BTreeMap::new(),
        StdRng::seed_from_u64(4),
    )
    .unwrap();
    let ports = offline::ports(
        chat.client,
        &outputs.live_secrets.lookup,
        &outputs.proxy_logging,
        &outputs.tool_calls,
    )
    .unwrap();
    let open = outputs
        .tool_calls
        .for_caller(&ToolCallCaller::Unauthenticated);
    open.set("probe", CacheValue::Integer(1_i64), Ttl::Absent);
    let seen = ports.tool_calls.for_key(None).get("probe");
    assert!(matches!(seen, Some(CacheValue::Integer(1_i64))));
}

#[tokio::test]
async fn shared_policies_live_updates() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let started = Arc::clone(&outputs.policies);
    let shared = from_outputs(outputs).await;
    assert!(Arc::ptr_eq(&started, &shared.policies));
    assert!(Arc::ptr_eq(&started.policies, &shared.policy_registry));
    assert!(Arc::ptr_eq(
        &started.attachments,
        &shared.attachment_registry
    ));
    assert!(started.persistence.is_none());
    assert!(started.policies.lock().unwrap().policies.is_empty());
    let config = config_for("policies:\n  after_start: {description: live}\n");
    shared
        .policies
        .init_policies(&config.sections.policy_engine)
        .await
        .unwrap();
    let registry = started.policies.lock().unwrap();
    assert!(registry.policies.contains_key("after_start"));
    drop(registry);
}

#[tokio::test]
async fn shared_classes_offline_ports() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    assert!(outputs.live_secrets.environment.lock().await.is_empty());
    let config = config_for("{}");
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(3)).unwrap();
    let logging = &outputs.proxy_logging;
    let ports = offline::ports(
        chat.client,
        &outputs.live_secrets.lookup,
        logging,
        &outputs.tool_calls,
    )
    .unwrap();
    assert!(Arc::ptr_eq(
        &ports.usage_cache,
        &logging.internal_usage_cache()
    ));
    assert!(Arc::ptr_eq(
        &ports.aws.secrets,
        &outputs.live_secrets.lookup
    ));
    assert!(ports.secrets.secret_str("UNSET").await.unwrap().is_none());
    assert!(ports.environment.lookup("UNSET").is_none());
    assert!(ports.strict_modes);
    assert!(!ports.add_function_to_prompt);
    assert!(ports.embedder.get().is_none());
    assert!(!ports.routes.routes.is_empty());
    let before = SystemTime::now();
    let at = ports.clock.now();
    assert!((before..=SystemTime::now()).contains(&at));
}

#[rstest]
#[case::routing_budgets("routing budget Redis operation failed")]
#[case::memory_response_cache("the in-memory response cache's Redis call failed")]
fn redis_failure_logs_without_credentials(#[case] message: &'static str) {
    let captured = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(Arc::new(captured.reopen().unwrap()))
        .finish();
    with_default(subscriber, || {
        let event = ServiceEvent {
            call_type: "get",
            duration: Duration::ZERO,
            key: Some("secret-code".to_owned()),
        };
        CacheEvents(message).failure(&event, &Error::other("secret-password"));
    });
    let text = read_to_string(captured.path()).unwrap();
    assert!(text.contains(message));
    assert!(!text.contains("secret-code"));
    assert!(!text.contains("secret-password"));
}
