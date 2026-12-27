#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as _;
use std::sync::Arc;
use std::time::Duration;
use std::{env, io};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::header::AUTHORIZATION;
use axum::http::{Method, Request, StatusCode};
use axum::routing::post;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::spend_increments::SpendIncrementInput;
use betterlite_auth::spend_reseed::cache::ReseedCache as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::spend_storage::{ENV_MAX_PROMPT_LENGTH, ENV_STORE_PROMPTS, SpendUpdates};
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::redis_spend::log_row::SpendLogValue;
use betterlite_db::spend_log_storage::postgres::PostgresSpendLogsWriter;
use betterlite_db::spend_queues::entity::SpendAmount;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::spend_bodies::session::SpendTimestamp;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::routing_budget_state::spend_redis::set_local_spend;
use chrono::{DateTime, Utc};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::runtime::Builder;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::billing::capture_handle;
use super::estimates::estimates;
use super::reports::{handles, logs, report_users};
use super::secrets::WorkerError;
use super::{cli_writer_store, mount, mount_public, start, startup_inputs};
use crate::alerting::budget_alerts::CustomerSpend;
use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::options::RuntimeOptions;
use crate::app::callbacks::alerting::spend::SpendSender;
use crate::auth::route_match::{CALLBACK_LOGS_PATH, admit};
use crate::budget_services::tests::support::counter;
use crate::cache_activity_routes::CACHE_ACTIVITY_PATH;
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::proxy_router::tests::{router_from_config, router_over};
use crate::routes::tests::{
    ReplicaPair, empty_config, executor_and_shared, router, state_for, state_over,
};
use crate::routing::prompt_affinity::tests::{event as success_event, payload};
use crate::routing::routing_budgets::tests::{install_local, shutdown};
use crate::spend::callbacks::logger::CALLBACK_NAME;
use crate::spend::callbacks::ports::{CallbackAlerts as _, CallbackSpend};
use crate::spend::capture_rate::credentials::BillingCredentialError;
use crate::spend::runtime::tests::support::{parts_with, pricing};
use crate::spend::runtime::{SpendRuntime, SpendRuntimeSettings};
use crate::spend::startup::tests::{
    ColdVault, PromptSource, cancel_lookup, dispatch_prompt, install_vault, seed_storage,
    stalled_prompts,
};
use crate::spend_cache_update::cache::SpendCache;
use crate::state::ServerState;

fn master_key_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master\n")
    .unwrap()
}

async fn status_of(application: Router, uri: &str, authorization: Option<&str>) -> StatusCode {
    let mut request = Request::get(uri);
    if let Some(value) = authorization {
        request = request.header(AUTHORIZATION, value);
    }
    application
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[rstest]
#[case::cache_activity(CACHE_ACTIVITY_PATH, true)]
#[case::gateway_activity("/gateway/daily/activity", true)]
#[case::distinct("/tag/distinct", false)]
#[tokio::test]
async fn spend_mount_answers_the_routes_the_gate_admits(#[case] uri: &str, #[case] routed: bool) {
    let mounted = mount(Router::new(), &state_for(&empty_config()));
    let status = status_of(mounted, uri, None).await;
    assert_eq!(status != StatusCode::NOT_FOUND, routed);
}

#[rstest]
#[case::distinct("/tag/distinct")]
#[case::daily_active_users("/tag/dau")]
#[case::weekly_active_users("/tag/wau")]
#[case::monthly_active_users("/tag/mau")]
#[case::summary("/tag/summary?start_date=2024-01-01&end_date=2024-01-02")]
#[case::per_user("/tag/user-agent/per-user-analytics")]
#[tokio::test]
async fn spend_mount_public_guards_every_analytics_get(#[case] uri: &str) {
    let mounted = mount_public(Router::new(), &state_for(&master_key_config()));
    let refused = status_of(mounted.clone(), uri, None).await;
    assert_eq!(refused, StatusCode::UNAUTHORIZED);
    // without a database every handler answers LiteLLM's db_not_connected 500
    let answered = status_of(mounted, uri, Some("Bearer sk-master")).await;
    assert_eq!(answered, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn spend_mount_public_leaves_other_paths_unrouted() {
    let mounted = mount_public(Router::new(), &state_for(&master_key_config()));
    let tag_user = status_of(mounted.clone(), "/tag/user", Some("Bearer sk-master")).await;
    assert_eq!(tag_user, StatusCode::NOT_FOUND);
    let gateway = status_of(mounted, "/gateway/daily/activity", Some("Bearer sk-master")).await;
    assert_eq!(gateway, StatusCode::NOT_FOUND);
}

#[rstest]
#[case::distinct("/tag/distinct")]
#[case::daily_active_users("/tag/dau")]
#[case::weekly_active_users("/tag/wau")]
#[case::monthly_active_users("/tag/mau")]
#[case::summary("/tag/summary?start_date=2024-01-01&end_date=2024-01-02")]
#[case::per_user("/tag/user-agent/per-user-analytics")]
#[case::gateway_activity("/gateway/daily/activity")]
#[tokio::test]
async fn spend_routes_reach_their_handler_behind_auth(#[case] uri: &str) {
    let application = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
    let refused = status_of(application.clone(), uri, None).await;
    assert_eq!(refused, StatusCode::UNAUTHORIZED);
    let answered = status_of(application, uri, Some("Bearer sk-master")).await;
    assert_eq!(answered, StatusCode::INTERNAL_SERVER_ERROR);
}

#[rstest]
#[case::activity(Method::GET, "/global/activity")]
#[case::activity_model(Method::GET, "/global/activity/model")]
#[case::activity_provider(Method::GET, "/global/spend/provider")]
#[case::deployment_errors(Method::GET, "/global/activity/exceptions/deployment")]
#[case::errors(Method::GET, "/global/activity/exceptions")]
#[case::reset(Method::POST, "/global/spend/reset")]
#[case::refresh(Method::POST, "/global/spend/refresh")]
#[case::end_users(Method::GET, "/global/all_end_users")]
#[case::end_user_spend(Method::POST, "/global/spend/end_users")]
#[case::keys(Method::GET, "/spend/keys")]
#[case::users(Method::GET, "/spend/users")]
#[case::tags(Method::GET, "/spend/tags")]
#[case::all_tags(Method::GET, "/global/spend/all_tag_names")]
#[case::daily_tags(Method::GET, "/global/spend/tags")]
#[case::monthly(Method::GET, "/global/spend/logs")]
#[case::total(Method::GET, "/global/spend")]
#[case::key_totals(Method::GET, "/global/spend/keys")]
#[case::model_totals(Method::GET, "/global/spend/models")]
#[case::team_totals(Method::GET, "/global/spend/teams")]
#[case::calculate(Method::POST, "/spend/calculate")]
#[case::budgets(Method::GET, "/provider/budgets")]
#[case::key(Method::GET, "/key/spend/report")]
#[case::user(Method::GET, "/user/spend/report")]
#[case::team(Method::GET, "/team/spend/report")]
#[case::organization(Method::GET, "/organization/spend/report")]
#[case::global(Method::GET, "/global/spend/report")]
#[case::detail(Method::GET, "/spend/logs/ui/r1")]
#[case::legacy(Method::GET, "/spend/logs")]
#[case::session(Method::GET, "/spend/logs/session/ui")]
#[case::ui(Method::GET, "/spend/logs/ui")]
#[case::public_v2(Method::GET, "/spend/logs/v2")]
#[case::capture(Method::GET, "/spend/capture_rate")]
#[tokio::test]
async fn reports_mount_admits_every_method_and_path(#[case] method: Method, #[case] path: &str) {
    admit(path, method.as_str()).unwrap();
    let application = mount(Router::new(), &state_for(&empty_config()));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
    assert_ne!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn reports_full_router_guards_reports_and_mounts_replay_once() {
    let state = state_for(&master_key_config());
    let application = router(state, Router::new(), Router::new());
    let replay = Request::post(CALLBACK_LOGS_PATH)
        .body(Body::empty())
        .unwrap();
    let reply = application.clone().oneshot(replay).await.unwrap();
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    let path = "/global/activity";
    let denied = status_of(application.clone(), path, None).await;
    assert_eq!(denied, StatusCode::UNAUTHORIZED);
    let missing_dates = status_of(application, path, Some("Bearer sk-master")).await;
    assert_eq!(missing_dates, StatusCode::BAD_REQUEST);
}

#[rstest]
#[case::unmounted_prediction("/global/predict/spend/logs")]
#[case::unknown_chart("/global/activity/exceptions/other")]
#[case::unknown_log("/spend/logs/ui/r1/extra")]
#[test]
fn reports_leave_unmounted_paths_unrecognized(#[case] path: &str) {
    admit(path, "GET").unwrap_err();
}

#[tokio::test]
async fn reports_failed_billing_worker_marks_credentials_unavailable() {
    let cause = io::Error::other("no thread resources");
    let error = BillingCredentialError::from(WorkerError::Start(cause));
    let source = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
    assert_eq!(source.to_string(), "no thread resources");
    let slots = Semaphore::new(0);
    slots.close();
    let closed = WorkerError::Closed(slots.acquire().await.unwrap_err());
    assert!(BillingCredentialError::from(closed).source().is_some());
    let (sender, receiver) = oneshot::channel::<()>();
    drop(sender);
    let missing = WorkerError::MissingResult(receiver.await.unwrap_err());
    assert!(BillingCredentialError::from(missing).source().is_some());
}

#[tokio::test]
async fn reports_cancelled_billing_lookup_drains_with_spend() {
    let state = with_runtime(&empty_config(), BTreeMap::new(), true);
    let credentials = capture_handle(&state).credentials;
    cancel_lookup(&state.shared, credentials).await;
}

#[test]
fn reports_success_dispatch_with_one_blocking_thread() {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let stored = runtime.block_on(dispatch_prompt());
    runtime.shutdown_timeout(Duration::from_secs(1));
    assert!(stored);
}

#[tokio::test(start_paused = true)]
async fn reports_stalled_prompt_reads_and_exhausted_slots_fail_closed() {
    let state = state_for(&empty_config());
    stalled_prompts(&state).await;
}

#[tokio::test]
async fn reports_capture_uses_the_shared_billing_secret() {
    let state = with_runtime(&empty_config(), BTreeMap::new(), true);
    let credentials = capture_handle(&state).credentials;
    credentials.admin_key().unwrap_err();
    assert!(credentials.resolve().await.unwrap().is_none());
    install_vault(
        &state.shared,
        Arc::new(ColdVault {
            name: "OPENAI_ADMIN_KEY",
            value: Some("from-vault"),
        }),
    );
    let key = credentials.resolve().await.unwrap().unwrap();
    assert_eq!(key.expose_secret(), "from-vault");
}

#[tokio::test]
async fn reports_capture_follows_key_rotation() {
    let state = with_runtime(&empty_config(), BTreeMap::new(), true);
    let live = &state.shared.live_secrets.environment;
    live.lock()
        .await
        .insert("OPENAI_ADMIN_KEY".to_owned(), "initial".to_owned());
    let credentials = capture_handle(&state).credentials;
    let initial = credentials.resolve().await.unwrap().unwrap();
    assert_eq!(initial.expose_secret(), "initial");
    live.lock()
        .await
        .insert("OPENAI_ADMIN_KEY".to_owned(), "rotated".to_owned());
    let current = credentials.resolve().await.unwrap().unwrap();
    assert_eq!(current.expose_secret(), "rotated");
}

#[tokio::test]
async fn reports_log_readers_share_visibility_and_storage() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  cold_storage_custom_logger: s3_v2\n")
    .unwrap();
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let state = state_over(&config, Some(stores));
    let (sessions, list, legacy, detail) = logs(&state, report_users(&state));
    assert!(list.store.is_some());
    assert!(legacy.store.is_some());
    assert!(list.enricher.is_some());
    assert!(Arc::ptr_eq(
        &sessions.store.unwrap(),
        &list.sessions.unwrap()
    ));
    assert!(sessions.scope.is_some());
    assert!(list.scope.is_some());
    assert!(detail.visibility.is_some());
    assert_eq!(detail.cold_storage.selected.as_deref(), Some("s3_v2"));
    assert!(detail.cold_storage.injected.is_none());
    assert!(Arc::ptr_eq(&detail.loggers, &detail.cold_storage.loggers));
}

#[tokio::test]
async fn reports_estimates_read_router_aliases_and_budget_windows() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o}
router_settings:
  model_group_alias: {public: chat}
  provider_budget_config:
    openai: {budget_limit: 12, time_period: 1d}
",
    )
    .unwrap();
    let state = state_for(&config);
    let handle = &state.shared.router;
    let service = estimates(&state).unwrap();
    assert!((service.router)().is_none());
    assert!(handle.install(router_from_config(&config, false)));
    let port = (service.router)().unwrap();
    assert_eq!(port.deployments().first().unwrap().model_name, "chat");
    let alias = port.model_group_alias().get("public").unwrap();
    assert_eq!(alias.resolved(), Some("chat"));
    let budget = port
        .provider_budget_config()
        .unwrap()
        .get("openai")
        .unwrap();
    assert_eq!(budget.max_budget, Some(Decimal::from(12_u32)));
    assert_eq!(budget.budget_duration.as_deref(), Some("1d"));
    assert!(port.budget_limiter().is_none());
}

#[tokio::test]
async fn reports_cli_writer_builds_the_configured_pool() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  database_url: postgresql://localhost/reporting\n")
    .unwrap();
    let writer = cli_writer_store(&state_for(&config)).unwrap();
    assert!(writer.pool.is_some());
}

fn with_runtime(
    config: &Config,
    environment: BTreeMap<String, String>,
    connected: bool,
) -> Arc<ServerState> {
    let stores =
        connected.then(|| RoutedStores::writer_only(Arc::new(PostgresStore { pool: None })));
    let (executor, shared) = executor_and_shared(config, environment, stores);
    seed_storage(&shared, config);
    let settings =
        SpendRuntimeSettings::from_policy(&config.sections.spend_storage, &shared.environment)
            .unwrap();
    let mut parts = parts_with(pricing());
    parts.spend_logs = shared.db.as_deref().map(|store| {
        Arc::new(PostgresSpendLogsWriter {
            store: store.clone(),
        })
    });
    let runtime = SpendRuntime::new(settings, parts).unwrap();
    let installed = shared.spend_runtime.get_or_init(|| Arc::clone(&runtime));
    assert!(Arc::ptr_eq(installed, &runtime));
    Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

#[tokio::test]
async fn reports_start_uses_shared_database_budget_and_policy() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings:
  disable_spend_updates: true
litellm_settings:
  disable_end_user_cost_tracking: false
  enable_end_user_cost_tracking_prometheus_only: true
",
    )
    .unwrap();
    let environment = BTreeMap::from([(ENV_STORE_PROMPTS.to_owned(), "true".to_owned())]);
    let state = with_runtime(&config, environment, true);
    let shared = &state.shared;
    let runtime = shared.spend_runtime.get().unwrap();
    let mut registry = CallbackRegistry::new(8);
    let inputs = startup_inputs(&state, runtime, &mut registry);
    assert!(Arc::ptr_eq(
        inputs.database.as_ref().unwrap(),
        shared.db.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(&inputs.settlement, &shared.budget.settlement()));
    let ports = inputs.parts.as_ref().unwrap();
    assert!((ports.deployments)().is_none());
    let cache: Arc<dyn SpendCache> = Arc::<AuthCache<_>>::clone(&shared.auth_cache);
    assert!(Arc::ptr_eq(&ports.cache, &cache));
    assert!(inputs.picker.tracebacks.same_channel(&runtime.tracebacks));
    assert_eq!(inputs.picker.spend_updates, SpendUpdates::Disabled);
    assert!(inputs.picker.policy.snapshot().await.0.store_bodies);
    assert_eq!(
        inputs.picker.end_user,
        EndUserCostTrackingSettings {
            disable_end_user_cost_tracking: Some(false),
            enable_prometheus_only: Some(true),
        }
    );
}

#[tokio::test]
async fn reports_shadow_charges_use_the_shared_counter_pair() {
    let state = with_runtime(&empty_config(), BTreeMap::new(), true);
    let shared = &state.shared;
    let runtime = shared.spend_runtime.get().unwrap();
    let mut registry = CallbackRegistry::new(8);
    let inputs = startup_inputs(&state, runtime, &mut registry);
    let key = "spend:shadow_eval:reports";
    (inputs.shadow_spend.write_spend)(key.to_owned(), Decimal::ONE)
        .await
        .unwrap();
    let counters = shared.budget.spend_counters().unwrap();
    let read = counters
        .reader
        .read_spend(key, Decimal::ZERO, Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(read, Decimal::ONE);
    let shadow = (inputs.shadow_spend.read_spend)(key.to_owned(), Decimal::ZERO, Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(shadow, Decimal::ONE);
}

#[rstest]
#[case::disconnected(false, "true", 0)]
#[case::local(true, "false", 1)]
#[case::collector(true, "true", 1)]
#[tokio::test]
async fn reports_start_registers_only_with_a_database(
    #[case] connected: bool,
    #[case] collector: &str,
    #[case] registrations: usize,
) {
    let environment = BTreeMap::from([
        ("LITELLM_COLLECTOR_ENABLED".to_owned(), collector.to_owned()),
        (
            "LITELLM_COLLECTOR_ADDRESS".to_owned(),
            format!("unix://{}/b8662.sock", env::temp_dir().display()),
        ),
        (
            "LITELLM_COLLECTOR_DRAIN_TIMEOUT_SECONDS".to_owned(),
            "0.2".to_owned(),
        ),
    ]);
    let state = with_runtime(&empty_config(), environment, connected);
    start(&state).await;
    {
        let registry = state.shared.callbacks.read().unwrap();
        let count = |list| {
            registry
                .list_identities(list)
                .iter()
                .filter(|identity| identity.class_name == CALLBACK_NAME)
                .count()
        };
        assert_eq!(count(CallbackList::Callbacks), registrations);
        assert_eq!(count(CallbackList::Success), registrations);
    }
    let producer = state.shared.spend_producer.get();
    assert_eq!(producer.is_some(), connected && collector == "true");
    if let Some(handle) = producer {
        handle.drain().await;
    }
}

#[tokio::test]
async fn reports_start_without_installed_runtime_keeps_registry_empty() {
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let state = state_over(&empty_config(), Some(stores));
    start(&state).await;
    assert!(state.shared.spend_producer.get().is_none());
    let credentials = capture_handle(&state).credentials;
    credentials.resolve().await.unwrap_err();
    let registry = state.shared.callbacks.read().unwrap();
    assert!(
        !registry
            .list_identities(CallbackList::Success)
            .iter()
            .any(|identity| identity.class_name == CALLBACK_NAME)
    );
}

#[tokio::test]
async fn reports_writer_charges_the_installed_runtime() {
    let state = with_runtime(&empty_config(), BTreeMap::new(), true);
    let runtime = state.shared.spend_runtime.get().unwrap();
    let mut registry = CallbackRegistry::new(8);
    let inputs = startup_inputs(&state, runtime, &mut registry);
    assert!(!inputs.picker.policy.snapshot().await.0.store_bodies);
    assert_eq!(inputs.picker.spend_updates, SpendUpdates::Allowed);
    let defaults = EndUserCostTrackingSettings::default();
    assert_eq!(inputs.picker.end_user, defaults);
    let writer = inputs.parts.unwrap().write;
    let kwargs: JsonObject = serde_json::from_str(r#"{"model": "gpt-4o"}"#).unwrap();
    let spend = callback_spend(&kwargs);
    assert!(writer.write(&spend).await);
    runtime.sender.lock().unwrap().take();
    runtime.shutdown_signal.cancel();
    runtime.tasks.close();
    runtime.tasks.wait().await;
    let charges = runtime.entity.flush_aggregated_transactions().unwrap();
    assert_eq!(
        charges.user_list_transactions.get("u1"),
        Some(&SpendAmount(Decimal::ONE))
    );
}

fn callback_spend(kwargs: &JsonObject) -> CallbackSpend<'_> {
    let stamp = SpendTimestamp::Aware(DateTime::<Utc>::UNIX_EPOCH.fixed_offset());
    CallbackSpend {
        kwargs,
        response: None,
        response_names: &[],
        realtime_names: &[],
        response_cost: Decimal::ONE,
        token: Some("hashed-key"),
        user_id: Some("u1"),
        end_user_id: None,
        team_id: None,
        org_id: None,
        project_id: None,
        start_time: stamp,
        end_time: stamp,
    }
}

#[tokio::test]
async fn reports_writer_reloads_prompt_limits_and_generates_fresh_sessions() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  store_prompts_in_spend_logs: true\n")
    .unwrap();
    let environment = BTreeMap::from([(ENV_STORE_PROMPTS.to_owned(), "false".to_owned())]);
    let state = with_runtime(&config, environment, true);
    let shared = &state.shared;
    let runtime = shared.spend_runtime.get().unwrap();
    let mut registry = CallbackRegistry::new(8);
    let inputs = startup_inputs(&state, runtime, &mut registry);
    let writer = inputs.parts.unwrap().write;
    let kwargs = serde_json::from_str(
        r#"{"model":"gpt-4o","standard_logging_object":{"response":"answer"}}"#,
    )
    .unwrap();
    let spend = callback_spend(&kwargs);
    assert!(writer.write(&spend).await);
    let first = runtime.logs.dequeue(1).pop().unwrap();
    assert_eq!(
        first.get("response"),
        Some(&SpendLogValue::Text("answer".to_owned()))
    );
    let limit = ENV_MAX_PROMPT_LENGTH.to_owned();
    let variables = &shared.live_secrets.environment;
    variables.lock().await.insert(limit, "4".to_owned());
    assert!(writer.write(&spend).await);
    let second = runtime.logs.dequeue(1).pop().unwrap();
    assert!(
        matches!(second.get("response"), Some(SpendLogValue::Text(text)) if text.contains("litellm_truncated"))
    );
    assert_ne!(
        first.get("session_id").unwrap(),
        second.get("session_id").unwrap()
    );
    let settings = &shared.config_sync.live_config;
    let mut live = settings.lock().await;
    live.general_settings.load_yaml(BTreeMap::new());
    drop(live);
    assert!(!inputs.picker.policy.snapshot().await.0.store_bodies);
}

#[tokio::test]
async fn reports_increments_reach_the_auth_counter_cache() {
    let state = with_runtime(&empty_config(), BTreeMap::new(), true);
    let shared = &state.shared;
    let runtime = shared.spend_runtime.get().unwrap();
    let mut registry = CallbackRegistry::new(8);
    let inputs = startup_inputs(&state, runtime, &mut registry);
    let ports = inputs.parts.unwrap();
    let key = "spend:user:u1";
    shared
        .spend_counter_cache
        .memory_set(key, Decimal::TWO)
        .await
        .unwrap();
    let _batch = ports.batch.open(&BTreeSet::from([key.to_owned()]));
    let input = SpendIncrementInput {
        token: None,
        team_id: None,
        user_id: Some("u1"),
        response_cost: Some(Decimal::ONE),
        org_id: None,
        budget_reservation: None,
        end_user_id: None,
        tags: None,
        request_started_at: None,
        model_access_groups: None,
        project_id: None,
    };
    ports.counters.increment(&input).await.unwrap();
    let amount = counter(&shared.spend_counter_cache, key).await;
    assert_eq!(amount, Some(Decimal::from(3_i32)));
}

fn alert_sender(url: String, destinations: Vec<AlertDestination>) -> SpendSender {
    let state = state_for(&empty_config());
    let environment = BTreeMap::from([("WEBHOOK_URL".to_owned(), url)]);
    let mut options = RuntimeOptions::standalone(
        Arc::new(environment),
        state.shared.http.clone(),
        Arc::new(|| 1.0_f64),
        TaskTracker::new(),
        Arc::clone(&state.shared.model_cost),
    );
    options.alerting = Some(destinations);
    SpendSender {
        runtime: Arc::new(AlertRuntime::new(options).unwrap()),
    }
}

async fn webhook(servers: &mut JoinSet<()>) -> (String, mpsc::Receiver<Bytes>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (bodies, received) = mpsc::channel(3);
    let service = Router::new().route(
        "/",
        post(move |body: Bytes| async move {
            bodies.send(body).await.unwrap();
        }),
    );
    servers.spawn(async move {
        axum::serve(listener, service).await.unwrap();
    });
    (url, received)
}

#[tokio::test]
async fn reports_alerts_post_customer_spend_only_to_configured_webhooks() {
    let mut servers = JoinSet::new();
    let (url, mut received) = webhook(&mut servers).await;
    let enabled = alert_sender(url.clone(), vec![AlertDestination::Webhook]);
    let disabled = alert_sender(url, Vec::new());
    let charge = |customer| CustomerSpend {
        token: Some("hash"),
        end_user_id: customer,
        key_alias: Some("alias"),
        response_cost: Some(Decimal::ONE),
        max_budget: None,
    };
    disabled.customer_spend(charge(Some("disabled"))).await;
    enabled.customer_spend(charge(None)).await;
    enabled.customer_spend(charge(Some("customer"))).await;
    let body = received.try_recv().unwrap();
    let event: JsonObject = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        event.get("customer_id"),
        Some(&Json::Text("customer".to_owned()))
    );
    assert_eq!(
        event.get("event"),
        Some(&Json::Text("spend_tracked".to_owned()))
    );
    assert_eq!(event.get("max_budget"), Some(&Json::Null));
    assert_eq!(
        event.get("event_group"),
        Some(&Json::Text("end_user".to_owned()))
    );
    assert_eq!(event.get("token"), Some(&Json::Text("hash".to_owned())));
    assert_eq!(
        event.get("key_alias"),
        Some(&Json::Text("alias".to_owned()))
    );
    assert_eq!(event.len(), 18);
    assert!(received.try_recv().is_err());
    servers.shutdown().await;
}

#[tokio::test]
async fn reports_alerts_cache_tracking_failures_per_model() {
    let sender = alert_sender(String::new(), Vec::new());
    sender.failed_tracking("missing cost", "foo").await;
    let cache = sender.runtime.snapshot().cache;
    let entry = cache
        .async_get_cache("budget_alerts:failed_tracking:foo", false)
        .await;
    assert_eq!(entry, Some(Json::Text("SENT".to_owned())));
}

#[tokio::test]
async fn reports_failures_resolve_key_and_team_from_auth_stores() {
    let db = ReplicaPair::open().await;
    db.seed(
        r#"
        INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('u1','internal_user');
        INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias) VALUES ('t1','research');
        INSERT INTO "LiteLLM_VerificationToken" (token,user_id,key_alias,team_id,models,blocked)
        VALUES ('hashed-id','u1','lab','t1','{}',false);
    "#,
    )
    .await;
    let state = state_over(&empty_config(), Some(db.stores.clone()));
    let settings = SpendRuntimeSettings::from_policy(
        &state.config.sections.spend_storage,
        &state.shared.environment,
    )
    .unwrap();
    let runtime = SpendRuntime::new(settings, parts_with(pricing())).unwrap();
    let mut registry = CallbackRegistry::new(8);
    let inputs = startup_inputs(&state, &runtime, &mut registry);
    let identity = inputs.parts.unwrap().identity.unwrap();
    let facts = identity.key_facts("hashed-id").await.unwrap();
    assert_eq!(facts.user_id.as_deref(), Some("u1"));
    assert_eq!(facts.team_id.as_deref(), Some("t1"));
    assert_eq!(facts.key_alias.as_deref(), Some("lab"));
    let alias = identity.team_alias("t1").await.unwrap();
    assert_eq!(alias.as_deref(), Some("research"));
    drop(state);
    db.close().await;
}

#[rstest]
#[case::gateway("/gateway/daily/activity", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::budgets("/provider/budgets", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::global_report("/global/spend/report", StatusCode::BAD_REQUEST)]
#[case::analytics("/tag/distinct", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn reports_keep_activity_and_analytics_behind_their_guards(
    #[case] path: &str,
    #[case] authenticated: StatusCode,
) {
    let state = state_for(&master_key_config());
    let application = router(state, Router::new(), Router::new());
    let denied = status_of(application.clone(), path, None).await;
    assert_eq!(denied, StatusCode::UNAUTHORIZED);
    let reply = status_of(application, path, Some("Bearer sk-master")).await;
    assert_eq!(reply, authenticated);
}

#[rstest]
#[case::connected(true)]
#[case::disconnected(false)]
#[tokio::test]
async fn reports_handles_follow_the_shared_database(#[case] connected: bool) {
    let state = with_runtime(&empty_config(), BTreeMap::new(), connected);
    let prices = estimates(&state).unwrap();
    let ports = handles(&state, report_users(&state), Arc::clone(&prices));
    assert!(Arc::ptr_eq(&ports.estimates, &prices));
    assert!(ports.activity.deployments.is_some());
    assert_eq!(ports.activity.store.is_some(), connected);
    assert_eq!(ports.diagnostics.store.is_some(), connected);
    assert_eq!(ports.totals.store.is_some(), connected);
    assert_eq!(ports.capture.spend.is_some(), connected);
    assert_eq!(ports.global_report.is_some(), connected);
    assert_eq!(ports.reports.is_some(), connected);
    assert_eq!(ports.tag_reports.is_some(), connected);
    assert_eq!(ports.log_payload.visibility.is_some(), connected);
    assert_eq!(ports.log_list.store.is_some(), connected);
    assert_eq!(ports.sessions.store.is_some(), connected);
    assert_eq!(ports.log_results.store.is_some(), connected);
}

fn provider_budget_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: gpt
    model_info: {id: first}
    litellm_params: {model: openai/gpt-4o, api_key: k}
router_settings:
  provider_budget_config:
    openai: {budget_limit: 10, time_period: 1d}",
    )
    .unwrap()
}

#[tokio::test]
async fn reports_start_exposes_served_model_metadata() {
    let config = provider_budget_config();
    let state = with_runtime(&config, BTreeMap::new(), true);
    let shared = &state.shared;
    assert!(shared.router.install(router_from_config(&config, false)));
    let runtime = shared.spend_runtime.get().unwrap();
    let mut registry = CallbackRegistry::new(8);
    let inputs = startup_inputs(&state, runtime, &mut registry);
    let deployments = inputs.parts.unwrap().deployments;
    let served = deployments().unwrap();
    assert!(served.model_info("absent").is_none());
    assert_eq!(
        served.model_info("first").unwrap().get("id"),
        Some(&Json::Text("first".to_owned()))
    );
}

#[tokio::test]
async fn reports_provider_budget_reads_the_installed_router_counter() {
    let config = provider_budget_config();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&config, false))
    );
    let tasks = install_local(&state).await;
    let service = estimates(&state).unwrap();
    let budgets = (service.router)().unwrap().budget_limiter().unwrap();
    let installed = state.routing_budgets.get().unwrap();
    let cache = installed.runtime.increments.cache.as_ref();
    set_local_spend(cache, "provider_spend:openai:1d", Decimal::TWO).unwrap();
    let current = budgets.current_provider_spend("openai").await.unwrap();
    assert_eq!(current, Some(Decimal::TWO));
    assert_eq!(budgets.current_provider_spend("other").await.unwrap(), None);
    shutdown(&tasks).await;
}

async fn registered_spend(state: &Arc<ServerState>) -> Arc<dyn CallbackLogger> {
    start(state).await;
    state
        .shared
        .spend_counter_cache
        .memory_set("spend:user:u1", Decimal::ONE)
        .await
        .unwrap();
    let callbacks = state.shared.callbacks.read().unwrap();
    callbacks
        .loggers(CallbackPhase::Success)
        .into_iter()
        .find(|logger| logger.callback_name() == CALLBACK_NAME)
        .unwrap()
}

#[tokio::test]
async fn reports_new_fallback_debits_only_its_current_groups() {
    let config = provider_budget_config();
    let state = with_runtime(&config, BTreeMap::new(), true);
    let shared = &state.shared;
    assert!(shared.router.install(router_from_config(&config, false)));
    let logger = registered_spend(&state).await;
    let cache = &shared.spend_counter_cache;
    let first = "spend:model_access_group:A";
    let second = "spend:model_access_group:B";
    cache.memory_set(first, Decimal::ONE).await.unwrap();
    cache.memory_set(second, Decimal::ONE).await.unwrap();

    let live = shared.router.get().unwrap();
    let mut catalog = live.catalog_snapshot();
    let mut fallback = catalog.models.first().unwrap().clone();
    fallback.model_info =
        serde_json::from_str(r#"{"id":"fallback","access_groups":["B"]}"#).unwrap();
    Arc::make_mut(&mut catalog).push(fallback);
    *live.catalog.write().unwrap() = catalog;

    let mut log = payload();
    log.request_model_access_groups = Some(vec!["A".to_owned(), "B".to_owned()]);
    log.model_id = Some("fallback".to_owned());
    log.metadata.user_api_key_user_id = Some("u1".to_owned());
    log.response_cost = Decimal::ONE;
    logger
        .async_log_success_event(success_event(log))
        .await
        .unwrap();
    assert_eq!(counter(cache, first).await, Some(Decimal::ONE));
    assert_eq!(counter(cache, second).await, Some(Decimal::TWO));
}

#[rstest]
#[case::environment(PromptSource::Environment)]
#[case::database(PromptSource::Database)]
#[case::managed(PromptSource::Managed)]
#[case::missing_secret(PromptSource::MissingSecret)]
#[case::yaml(PromptSource::Yaml)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reports_writer_follows_storage_and_cache_reloads(#[case] source: PromptSource) {
    let state = with_runtime(&empty_config(), BTreeMap::new(), true);
    let shared = &state.shared;
    let logger = registered_spend(&state).await;
    source.change(shared, true).await;
    let queue = &shared.spend_runtime.get().unwrap().logs;
    let mut log = payload();
    log.metadata.user_api_key_user_id = Some("u1".to_owned());
    log.call_type = "_arealtime".to_owned();
    log.response = Some(Json::Text("answer".to_owned()));
    let success = success_event(log);
    logger
        .async_log_success_event(Arc::clone(&success))
        .await
        .unwrap();
    let first = queue.dequeue(1).pop().unwrap();
    let off = SpendLogValue::Text("Cache OFF".to_owned());
    let hidden = SpendLogValue::Text("{}".to_owned());
    assert_eq!(first.get("cache_key"), Some(&off));
    assert_ne!(first.get("messages").unwrap(), &hidden);
    assert_eq!(
        first.get("response"),
        Some(&SpendLogValue::Text("answer".to_owned()))
    );

    source.change(shared, false).await;
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    shared.cache_reinit.init_cache(&params).unwrap();
    logger.async_log_success_event(success).await.unwrap();
    let second = queue.dequeue(1).pop().unwrap();
    assert_ne!(second.get("cache_key").unwrap(), &off);
    assert_eq!(second.get("messages"), Some(&hidden));
    assert_eq!(second.get("response"), Some(&hidden));
}

#[derive(Deserialize)]
struct Quote {
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    cost: Decimal,
}

async fn quote(application: Router) -> Decimal {
    let body = r#"{"model":"public","messages":[{"role":"user","content":"hi"}]}"#;
    let request = Request::post("/spend/calculate")
        .body(Body::from(body))
        .unwrap();
    let reply = application.oneshot(request).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let bytes = to_bytes(reply.into_body(), 1024).await.unwrap();
    serde_json::from_slice::<Quote>(&bytes).unwrap().cost
}

#[tokio::test]
async fn reports_mounted_estimates_follow_deployment_prices() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("router_settings:\n  model_group_alias: {public: chat}\n")
    .unwrap();
    // Startup and database sync retain the raw model entries, including token overrides.
    let entries = serde_saphyr::from_str(
        "- model_name: chat
  litellm_params: {model: openai/gpt-4o-mini, input_cost_per_token: 0.125, output_cost_per_token: 1}
- model_name: chat
  litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.25, output_cost_per_token: 1}",
    )
    .unwrap();
    let state = state_for(&config);
    let handle = &state.shared.router;
    assert!(handle.install(router_over(&config, entries)));
    let mounted = mount(Router::new(), &state);
    let before = quote(mounted.clone()).await;
    assert!(before > Decimal::ZERO);
    let live = handle.get().unwrap();
    let mut catalog = live.catalog_snapshot();
    let last = Arc::make_mut(&mut catalog).models.last_mut().unwrap();
    last.litellm_params.insert(
        "input_cost_per_token".to_owned(),
        serde_json::from_str("0.5").unwrap(),
    );
    *live.catalog.write().unwrap() = catalog;
    let after = quote(mounted).await;
    assert_eq!(after, before.checked_mul(Decimal::TWO).unwrap());
}
