#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::reload::ReloadOutcome;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::scalars::IntOrText;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_server_base::route_read_through::ModelReadThrough;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheRequest;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{ServerInputs, StartupOutputs};
use crate::budget_services::error::BudgetServicesError;
use crate::budget_services::production::counter_cache;
use crate::server::chat_setup::chat_executor;
use crate::server::listener::ListenerOptions;
use crate::server::shared_state::{SharedStateError, shared_from_startup};
use crate::server::tests::run_with_listener;
use crate::server::{ServerError, application, run};
use crate::state::shared::Shared;
use crate::state::{ServerState, logging_wiring};

struct NeverFound;

#[async_trait::async_trait]
impl ModelReadThrough for NeverFound {
    async fn attempt_model(&self, _model: &str) -> bool {
        false
    }
}

const LIMITER: &str = "_PROXY_VirtualKeyModelMaxBudgetLimiter";

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap()
}

fn empty_config() -> Config {
    loaded("{}")
}

fn executor(config: &Config) -> ChatExecutor {
    chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap()
}

async fn shared_over(outputs: StartupOutputs) -> Arc<Shared> {
    let config = empty_config();
    let chat = executor(&config);
    shared_from_startup(&config, &chat, outputs, &TaskTracker::new(), false)
        .await
        .unwrap()
}

async fn unreachable_redis(outputs: &StartupOutputs) -> Arc<RedisCache> {
    let mut overrides: RedisOverrides = serde_json::from_str("{}").unwrap();
    overrides.host = Some("127.0.0.1".to_owned());
    overrides.port = Some(IntOrText::Value(1_i64));
    let request = RedisCacheRequest {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        redis_flush_size: None,
    };
    let wiring = &outputs.cache.reinit.env.wiring;
    let environment: BTreeMap<String, String> = BTreeMap::new();
    Arc::new(wiring.build(request, &environment).await.unwrap())
}

#[tokio::test]
async fn inputs_shared_holds_the_startup_instances() {
    let mut outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let store = Arc::new(PostgresStore { pool: None });
    outputs.db = Some(Arc::clone(&store));
    let auth_cache = Arc::clone(&outputs.auth_cache);
    let spend_counter_cache = Arc::clone(&outputs.spend_counter_cache);
    let router = Arc::clone(&outputs.router);
    let proxy_logging = Arc::clone(&outputs.proxy_logging);
    let python_hooks = Arc::clone(&outputs.python_hooks);
    let prometheus_registry = Arc::clone(&outputs.prometheus_registry);
    let failure_alerts = Arc::clone(&outputs.failure_alerts);
    let shutdown = Arc::clone(&outputs.shutdown);
    let in_flight = Arc::clone(&outputs.in_flight);
    let secrets = Arc::clone(&outputs.live_secrets.lookup);
    let factory = Arc::clone(&outputs.redis.factory);
    let response_cache = Arc::clone(&outputs.cache.slot);
    let proxy_config = Arc::clone(&outputs.proxy_config);
    let shared = shared_over(outputs).await;
    assert!(Arc::ptr_eq(shared.db.as_ref().unwrap(), &store));
    assert!(Arc::ptr_eq(&shared.auth_cache, &auth_cache));
    assert!(Arc::ptr_eq(
        &shared.spend_counter_cache,
        &spend_counter_cache
    ));
    assert!(Arc::ptr_eq(&shared.router, &router));
    assert!(Arc::ptr_eq(&shared.proxy_logging, &proxy_logging));
    assert!(Arc::ptr_eq(&shared.python_hooks, &python_hooks));
    assert!(Arc::ptr_eq(
        &shared.prometheus_registry,
        &prometheus_registry
    ));
    assert!(Arc::ptr_eq(&shared.failure_alerts, &failure_alerts));
    assert!(Arc::ptr_eq(&shared.shutdown, &shutdown));
    assert!(Arc::ptr_eq(&shared.in_flight, &in_flight));
    assert!(Arc::ptr_eq(&shared.secrets, &secrets));
    assert!(Arc::ptr_eq(&shared.redis.factory, &factory));
    assert!(Arc::ptr_eq(&shared.response_cache, &response_cache));
    assert!(Arc::ptr_eq(&shared.proxy_config, &proxy_config));
}

#[tokio::test]
async fn inputs_environment_is_a_snapshot_at_handoff() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let overlay = Arc::clone(&outputs.live_secrets.environment);
    overlay
        .lock()
        .await
        .insert("OVERLAY_VALUE".to_owned(), "resolved".to_owned());
    let shared = shared_over(outputs).await;
    overlay
        .lock()
        .await
        .insert("LATER_VALUE".to_owned(), "late".to_owned());
    let seen = shared.environment.get("OVERLAY_VALUE").map(String::as_str);
    assert_eq!(seen, Some("resolved"));
    assert!(!shared.environment.contains_key("LATER_VALUE"));
}

#[tokio::test]
async fn inputs_central_alerts_are_the_failure_slot() {
    let config = empty_config();
    let chat = executor(&config);
    let shared = shared_over(StartupOutputs::in_memory(&Arc::default()).unwrap()).await;
    let state = ServerState::new(&config, Arc::new(chat), Arc::clone(&shared));
    let central = &state.virtual_key_auth.central_ports.alerts;
    assert!(Arc::ptr_eq(central, &shared.failure_alerts.alerts));
}

#[tokio::test]
async fn inputs_router_views_read_the_given_handle() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let router = Arc::clone(&outputs.router);
    let shared = shared_over(outputs).await;
    assert!(Arc::ptr_eq(&shared.router_views.handle, &router));
    assert!(shared.router_views.current().is_none());
    assert!(
        router
            .install_from_config(&empty_config(), false, RouterConstruction::default())
            .unwrap()
    );
    assert!(shared.router_views.current().is_some());
}

#[tokio::test]
async fn inputs_cache_uses_the_usage_redis() {
    let mut outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let usage = unreachable_redis(&outputs).await;
    outputs.redis.usage = Some(Arc::clone(&usage));
    let shared = shared_over(outputs).await;
    let held = shared.cache.redis_cache.read().unwrap().clone();
    assert!(Arc::ptr_eq(&held.unwrap(), &usage));
    let attached = shared.redis.usage.as_ref().unwrap();
    assert!(Arc::ptr_eq(attached, &usage));
}

#[tokio::test]
async fn inputs_cache_is_memory_only_without_redis() {
    let shared = shared_over(StartupOutputs::in_memory(&Arc::default()).unwrap()).await;
    assert!(shared.cache.redis_cache.read().unwrap().is_none());
    assert!(!Arc::ptr_eq(&shared.cache, &shared.spend_counter_cache));
}

#[tokio::test]
async fn inputs_budget_is_built_once() {
    let shared = shared_over(StartupOutputs::in_memory(&Arc::default()).unwrap()).await;
    assert_eq!(Arc::strong_count(&shared.budget), 1_usize);
}

#[tokio::test]
async fn inputs_spend_producer_is_the_given_empty_slot() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let producer = Arc::clone(&outputs.spend_producer);
    let shared = shared_over(outputs).await;
    assert!(Arc::ptr_eq(&shared.spend_producer, &producer));
    assert!(shared.spend_producer.get().is_none());
    assert!(shared.pass_through_logging.get().is_none());
    assert!(shared.mcp_area.get().is_none());
}

#[tokio::test]
async fn inputs_application_registers_the_limiter_first() {
    let config = empty_config();
    let chat = executor(&config);
    let shared = shared_over(StartupOutputs::in_memory(&Arc::default()).unwrap()).await;
    let tasks = TaskTracker::new();
    let (app, state) = application(&config, chat, shared, &tasks).await.unwrap();
    let health = Request::get("/health/liveliness")
        .body(Body::empty())
        .unwrap();
    let answered = app.clone().oneshot(health).await.unwrap();
    assert_eq!(answered.status(), StatusCode::OK);
    let missing = Request::get("/no-such-route").body(Body::empty()).unwrap();
    let refused = app.oneshot(missing).await.unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    let listed = wiring
        .success
        .registry
        .read()
        .unwrap()
        .list_identities(CallbackList::Callbacks)
        .to_vec();
    assert_eq!(
        listed.first().map(|entry| entry.class_name.as_str()),
        Some(LIMITER)
    );
    let limiters = listed.iter().filter(|entry| entry.class_name == LIMITER);
    assert_eq!(limiters.count(), 1_usize);
    wiring.pipeline.stop().await;
    tasks.close();
    tasks.wait().await;
}

fn database_less_inputs(config: Config, port: u16) -> ServerInputs {
    let chat = executor(&config);
    let startup = StartupOutputs::in_memory(&chat.model_cost).unwrap();
    ServerInputs {
        config,
        chat,
        host: "127.0.0.1".to_owned(),
        port,
        listener: ListenerOptions::default(),
        startup,
    }
}

fn failing_budget_inputs(config: Config, port: u16) -> ServerInputs {
    let mut inputs = database_less_inputs(config, port);
    // a spend clock that is not finite makes the spend cache unreadable when the budget services build
    inputs.startup.spend_counter_cache =
        counter_cache(Arc::new(|| f64::NAN)).expect("the broken spend cache");
    inputs
}

fn assert_budget_cache_failure(error: ServerError) {
    let ServerError::SharedState(SharedStateError::Budget(source)) = error else {
        panic!("the budget build did not stop the server");
    };
    assert!(matches!(*source, BudgetServicesError::Cache(_)));
}

#[tokio::test]
async fn inputs_failing_budget_stops_run_with_listener_before_it_accepts() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let inputs = failing_budget_inputs(empty_config(), address.port());
    let error = run_with_listener(inputs, listener).await.unwrap_err();
    assert_budget_cache_failure(error);
    TcpStream::connect(address).await.unwrap_err();
}

// a taken port would fail with Bind, so the budget error proves the build runs before run binds
#[tokio::test]
async fn inputs_failing_budget_stops_run_before_it_binds() {
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let error = run(failing_budget_inputs(empty_config(), port))
        .await
        .unwrap_err();
    assert_budget_cache_failure(error);
}

#[tokio::test]
async fn inputs_disabled_reservations_serve_without_a_database() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let config = loaded("general_settings:\n  disable_budget_reservation: true\n");
    let inputs = database_less_inputs(config, address.port());
    let mut server = JoinSet::new();
    server.spawn(run_with_listener(inputs, listener));
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = "GET /health/liveliness HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert!(
        server.try_join_next().is_none(),
        "run stopped while it served"
    );
    server.abort_all();
}

#[tokio::test]
async fn inputs_model_sync_is_the_outputs_group() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let group = outputs.model_sync.clone();
    let shared = shared_over(outputs).await;
    let held = &shared.model_sync;
    assert!(Arc::ptr_eq(&held.deployment_sync, &group.deployment_sync));
    assert!(Arc::ptr_eq(
        &held.auto_router_catalog,
        &group.auto_router_catalog
    ));
    assert!(Arc::ptr_eq(&held.cost_map, &group.cost_map));
    assert!(Arc::ptr_eq(&held.beta_headers, &group.beta_headers));
    assert!(Arc::ptr_eq(&held.catalog_reload, &group.catalog_reload));
    assert!(Arc::ptr_eq(&held.spend_lock, &group.spend_lock));
    assert!(Arc::ptr_eq(&held.lock_events, &group.lock_events));
}

#[tokio::test]
async fn inputs_model_sync_keeps_the_given_read_through() {
    let mut outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let given: Arc<dyn ModelReadThrough> = Arc::new(NeverFound);
    outputs.model_sync.model_read_through = Some(Arc::clone(&given));
    let shared = shared_over(outputs).await;
    let held = shared.model_sync.model_read_through.as_ref().unwrap();
    assert!(Arc::ptr_eq(held, &given));
}

#[tokio::test]
async fn inputs_model_sync_in_memory_group_is_offline() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let group = &outputs.model_sync;
    assert!(group.auto_router_catalog.catalog().is_none());
    assert!(group.model_read_through.is_none());
    assert!(group.lock_events.get().is_none());
    group.deployment_sync.add_deployment().await;
}

#[tokio::test]
async fn inputs_config_sync_is_the_outputs_group() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let group = outputs.config_sync.clone();
    let shared = shared_over(outputs).await;
    let held = &shared.config_sync;
    assert!(Arc::ptr_eq(&held.pass_through, &group.pass_through));
    assert!(Arc::ptr_eq(&held.config_overlay, &group.config_overlay));
    assert!(Arc::ptr_eq(
        &held.runtime_overrides,
        &group.runtime_overrides
    ));
}

#[tokio::test]
async fn inputs_config_sync_in_memory_group_is_empty() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let group = &outputs.config_sync;
    let routes = &group.pass_through.routes;
    assert!(routes.lock().unwrap().table.order().is_empty());
    assert!(routes.lock().unwrap().endpoints.is_empty());
    let credentials = &group.pass_through.credentials;
    assert!(credentials.read().unwrap().deployments.is_empty());
    assert!(
        credentials
            .read()
            .unwrap()
            .vertex_by_deployment_key
            .is_empty()
    );
    assert!(group.runtime_overrides.get("default_team_params").is_none());
    let reloaded = group.config_overlay.reload_config().await.unwrap();
    assert_eq!(reloaded, ConfigWithBaseline::default());
    group
        .config_overlay
        .serve_pass_through_endpoints(&[])
        .await
        .unwrap();
}

#[tokio::test]
async fn inputs_model_cost_is_the_executor_store() {
    let config = empty_config();
    let chat = executor(&config);
    let outputs = StartupOutputs::in_memory(&chat.model_cost).unwrap();
    let shared = shared_from_startup(&config, &chat, outputs, &TaskTracker::new(), false)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&shared.model_cost, &chat.model_cost));
    let current = &shared.model_sync.cost_map.current;
    assert!(Arc::ptr_eq(current, &chat.model_cost));
    assert!(!chat.model_cost.load().catalog.entries.is_empty());
}

#[tokio::test]
async fn inputs_model_sync_offline_catalog_reload_reads_the_offline_cost_map() {
    let chat = executor(&empty_config());
    let outputs = StartupOutputs::in_memory(&chat.model_cost).unwrap();
    let group = &outputs.model_sync;
    assert!(group.reload_config.is_none());
    assert!(Arc::ptr_eq(
        &group.catalog_reload.current(),
        &group.cost_map.current.load()
    ));
    let ReloadOutcome::Reloaded(snapshot) = group.catalog_reload.reload().await else {
        panic!("the offline cost map is local and reloads without a network");
    };
    assert!(Arc::ptr_eq(&group.cost_map.current.load(), &snapshot));
    assert!(Arc::ptr_eq(&group.catalog_reload.current(), &snapshot));
}

#[tokio::test]
async fn inputs_spend_runtime_shares_the_lifespan_slot() {
    let outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let slot = Arc::clone(&outputs.spend_runtime);
    assert!(slot.get().is_none());
    let shared = shared_over(outputs).await;
    assert!(Arc::ptr_eq(&shared.spend_runtime, &slot));
}

#[tokio::test]
async fn inputs_routed_db_reaches_shared() {
    let mut outputs = StartupOutputs::in_memory(&Arc::default()).unwrap();
    assert!(outputs.routed_db.is_none());
    let stores = RoutedStores {
        writer: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    };
    outputs.routed_db = Some(stores.clone());
    let shared = shared_over(outputs).await;
    let routed = shared.routed_db.as_ref().unwrap();
    assert!(Arc::ptr_eq(&routed.availability, &stores.availability));
    assert!(Arc::ptr_eq(&routed.writer, &stores.writer));
    assert!(Arc::ptr_eq(&routed.reader, &stores.reader));
}
