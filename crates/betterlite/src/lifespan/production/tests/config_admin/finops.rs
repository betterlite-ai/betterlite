use std::future::poll_fn;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Path};
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use axum::{Extension, Router};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use betterlite_server_spend::finops::vantage_exports::{self, EXPORT_PATH, ExportState};
use betterlite_server_spend::finops::vantage_routes::{self, DELETE_PATH, VantageRoutesState};
use futures_util::FutureExt as _;
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::{JoinSet, yield_now};
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::super::lifespan_cases::close_database;
use super::super::support::{execute_sql, open_fixture};
use super::{CONFIG, FIRST, Gateway};
use crate::background_jobs::BackgroundJobInputs;
use crate::background_jobs::ports::{ExportJob, SpendExportKind, VantageSetup};
use crate::lifespan::tests::handoff_support::{Extra, Handoff, HandoffSetup, start_handoff};

const LIST: &str = r#"{"callbacks":["vantage"]}"#;
const SUCCESS: &str = r#"{"success_callback":["vantage"]}"#;
const YAML_SUCCESS: &str = "litellm_settings:\n  success_callback: [vantage]\n";
const GENERIC_VANTAGE: &str = "callback_settings:
  vantage:
    callback_type: generic_api
    endpoint: http://127.0.0.1:1/events
    headers: {X-Callback: generic}
litellm_settings:
  success_callback: [vantage]
";
const EMPTY: &str = r#"{"success_callback":[]}"#;
const COMPETING: &str = r#"{"success_callback":["focus","vantage"]}"#;
const ALIASES: &str = "callback_settings:
  west:
    callback_type: generic_api
    endpoint: http://127.0.0.1:1/events
    headers: {}
  east:
    callback_type: generic_api
    endpoint: http://127.0.0.1:1/events
    headers: {}
litellm_settings:
  callbacks: [west, east]
";
const LIMIT: Duration = Duration::from_secs(10);
const FLOAT_TIMEOUTS: &str = "callback_settings:
  west: {callback_type: generic_api, endpoint: 'http://127.0.0.1:1/events', headers: {}, timeout: 3.0}
  east: {callback_type: generic_api, endpoint: 'http://127.0.0.1:1/events', headers: {}, timeout: 2.5}
litellm_settings:
  callbacks: [west, east]
";
const AFFINITY: &str = "router_settings:
  optional_pre_call_checks: [deployment_affinity, responses_api_deployment_check, session_affinity]
";

struct Destinations {
    environment: String,
    stored: String,
    uploads: mpsc::Receiver<String>,
    server: JoinSet<()>,
}

impl Destinations {
    async fn listen() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (sender, uploads) = mpsc::channel(8);
        let route = post(move |Path(destination): Path<String>| {
            let sent = sender.clone();
            async move {
                sent.try_send(destination).unwrap();
                StatusCode::OK
            }
        });
        let app = Router::new().route("/{destination}/v2/integrations/local/costs.csv", route);
        let mut server = JoinSet::new();
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            environment: format!("{base}/environment"),
            stored: format!("{base}/stored"),
            uploads,
            server,
        }
    }

    fn variables(&self) -> [(&str, &str); 5] {
        [
            ("VANTAGE_API_KEY", "fixture"),
            ("VANTAGE_INTEGRATION_TOKEN", "local"),
            ("VANTAGE_BASE_URL", &self.environment),
            ("VANTAGE_EXPORT_FREQUENCY", "interval"),
            ("VANTAGE_EXPORT_INTERVAL_SECONDS", "86400"),
        ]
    }

    async fn seed(&self, store: &PostgresStore, settings: &str) {
        Self::callbacks(store, settings).await;
        let sql = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
            ('vantage_settings', jsonb_build_object('base_url', $1::text))"#;
        execute_sql(store, sql, &[&self.stored]).await;
    }

    async fn callbacks(store: &PostgresStore, settings: &str) {
        let sql = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
            ('litellm_settings', $1::text::jsonb)"#;
        execute_sql(store, sql, &[&settings]).await;
        let usage = r#"INSERT INTO "LiteLLM_DailyUserSpend"
            (id, user_id, date, api_key, model, spend, created_at, updated_at)
            VALUES ('row', 'user', '2026-01-01', 'fixture', 'gpt-4o', 1, NOW(), NOW() - INTERVAL '1 hour')"#;
        execute_sql(store, usage, &[]).await;
    }

    async fn boot(&self, yaml: &str, settings: &str) -> Gateway {
        let (fixture, opened) = open_fixture().await;
        self.seed(&opened.handle.store, settings).await;
        close_database(opened).await;
        Gateway::with_database(fixture, yaml, &self.variables()).await
    }

    async fn events(&self, yaml: &str, settings: &str, capacity: &str) -> Gateway {
        let (fixture, opened) = open_fixture().await;
        let store = &opened.handle.store;
        Self::callbacks(store, settings).await;
        let sql = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
            ('environment_variables', jsonb_build_object('vantage_base_url', $1::text))"#;
        execute_sql(store, sql, &[&self.stored]).await;
        close_database(opened).await;
        let mut variables = self.variables().to_vec();
        variables.push(("LITELLM_MAX_CALLBACKS", capacity));
        Gateway::with_database(fixture, yaml, &variables).await
    }

    async fn export(&mut self, app: &Gateway, destination: &str) {
        app.request(FIRST, EXPORT_PATH, "{}", StatusCode::OK).await;
        assert_eq!(self.uploads.try_recv().unwrap(), destination);
        assert!(self.uploads.is_empty());
    }
}

async fn set_callbacks(store: &PostgresStore, settings: &str) {
    let sql = r#"UPDATE "LiteLLM_Config" SET param_value = $1::text::jsonb
        WHERE param_name = 'litellm_settings'"#;
    execute_sql(store, sql, &[&settings]).await;
}

#[rstest]
#[case::models_skipped("  supported_db_objects: [mcp]\n", "", SUCCESS, "100")]
#[case::yaml_rejected("", YAML_SUCCESS, "{}", "0")]
#[case::database_rejected("", "", SUCCESS, "0")]
#[case::router_full("", "", SUCCESS, "1")]
#[case::proxy_full("", "", SUCCESS, "14")]
#[case::earlier_logger("", "", COMPETING, "15")]
#[case::least_busy(
    "",
    "router_settings:\n  routing_strategy: least-busy\n",
    SUCCESS,
    "15"
)]
#[case::budget("", "router_settings:\n  provider_budget_config: {}\n", SUCCESS, "15")]
#[case::tag_budget("", "litellm_settings:\n  tag_budget_config: {}\n", SUCCESS, "15")]
#[case::deployment_budget("", "      max_budget: 1\n", SUCCESS, "15")]
#[case::deployment_period("", "      budget_duration: 1h\n", SUCCESS, "15")]
#[case::routing_group(
    "",
    "router_settings:
  routing_groups:
    - group_name: pool
      models: [fast]
      routing_strategy: least-busy
",
    SUCCESS,
    "15"
)]
#[case::explicit_budget(
    "",
    "router_settings:\n  optional_pre_call_checks: [router_budget_limiting]\n",
    SUCCESS,
    "15"
)]
#[case::openmeter(
    "  supported_db_objects: [mcp]\n",
    "litellm_settings:\n  success_callback: [vantage, openmeter]\n",
    "{}",
    "15"
)]
#[case::dynamodb(
    "  supported_db_objects: [mcp]\n",
    "litellm_settings:\n  success_callback: [dynamodb, vantage]\n",
    "{}",
    "15"
)]
#[case::generic_override("  supported_db_objects: [mcp]\n", GENERIC_VANTAGE, "{}", "100")]
#[case::prompt_cache(
    "",
    "router_settings:\n  optional_pre_call_checks: [prompt_caching]\n",
    SUCCESS,
    "15"
)]
#[case::rate_limit(
    "",
    "router_settings:\n  optional_pre_call_checks: [enforce_model_rate_limits]\n",
    SUCCESS,
    "15"
)]
#[case::affinity("", AFFINITY, SUCCESS, "15")]
#[case::encrypted(
    "",
    "router_settings:\n  optional_pre_call_checks: [encrypted_content_affinity]\n",
    SUCCESS,
    "15"
)]
#[case::group_affinity(
    "",
    "router_settings:\n  model_group_affinity_config: {fast: [session_affinity]}\n",
    SUCCESS,
    "15"
)]
#[case::group_encrypted(
    "",
    "router_settings:\n  optional_pre_call_checks: []\n  model_group_affinity_config: {fast: [encrypted_content_affinity]}\n",
    SUCCESS,
    "16"
)]
#[case::agent("", "", r#"{"success_callback":["litellm_agent","vantage"]}"#, "15")]
#[case::prometheus("", "", r#"{"success_callback":["prometheus","vantage"]}"#, "15")]
#[case::group_and_budget(
    "",
    "router_settings:\n  provider_budget_config: {}\n  model_group_affinity_config: {fast: [encrypted_content_affinity]}\n",
    SUCCESS,
    "17"
)]
#[case::group_without_list(
    "",
    "router_settings:\n  model_group_affinity_config: {fast: [encrypted_content_affinity]}\n",
    SUCCESS,
    "16"
)]
#[case::anthropic_hook(
    "",
    "",
    r#"{"success_callback":["anthropic_cache_control_hook","vantage"]}"#,
    "15"
)]
#[case::vector_hook(
    "",
    "",
    r#"{"success_callback":["vector_store_pre_call_hook","vantage"]}"#,
    "15"
)]
#[tokio::test]
async fn unregistered_cannot_export(
    #[case] general: &str,
    #[case] callbacks: &str,
    #[case] database: &str,
    #[case] capacity: &str,
) {
    let mut targets = Destinations::listen().await;
    let config = CONFIG.replace("model_list:", &format!("{general}model_list:"));
    let yaml = format!("{config}{callbacks}");
    let app = targets.events(&yaml, database, capacity).await;
    let loaded = app
        .started
        .config_sync
        .shared
        .config_overlay
        .reload_config()
        .await
        .unwrap();
    let names = loaded.values["litellm_settings"]["success_callback"]
        .as_array()
        .unwrap();
    assert!(names.iter().any(|name| name == "vantage"));
    assert!(app.started.vantage_loggers.snapshot().is_empty());
    assert_events(&app.started.vantage_loggers, false);
    app.request(FIRST, EXPORT_PATH, "{}", StatusCode::NOT_FOUND)
        .await;
    assert!(targets.uploads.is_empty());
    app.stop().await;
    targets.server.shutdown().await;
}

#[tokio::test]
async fn retry_after_focus_removal() {
    let mut targets = Destinations::listen().await;
    let app = targets.events(CONFIG, EMPTY, "15").await;
    let store = &app.started.database.as_ref().unwrap().store;
    let sync = &app.started.model_sync.sync_port;
    set_callbacks(store, COMPETING).await;
    sync.add_deployment().await;
    app.request(FIRST, EXPORT_PATH, "{}", StatusCode::NOT_FOUND)
        .await;
    assert!(targets.uploads.is_empty());
    set_callbacks(store, SUCCESS).await;
    sync.add_deployment().await;
    targets.export(&app, "stored").await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    app.stop().await;
    targets.server.shutdown().await;
}

#[rstest]
#[case::logfire("", r#"{"success_callback":["logfire","vantage"]}"#, "15")]
#[case::langtrace("", r#"{"success_callback":["langtrace","vantage"]}"#, "15")]
#[case::aliases(ALIASES, SUCCESS, "16")]
#[case::zero_budget("      max_budget: 0\n", SUCCESS, "15")]
#[case::float_timeouts(FLOAT_TIMEOUTS, SUCCESS, "16")]
#[case::one_affinity(AFFINITY, SUCCESS, "16")]
#[case::datadog("", r#"{"success_callback":["datadog","vantage"]}"#, "15")]
#[case::generic("", r#"{"success_callback":["generic_api","vantage"]}"#, "15")]
#[case::no_usage_cache("", r#"{"success_callback":["dynamic_rate_limiter","vantage"]}"#, "15")]
#[tokio::test]
async fn last_slot_accepts_vantage(
    #[case] extra: &str,
    #[case] database: &str,
    #[case] limit: &str,
) {
    let mut targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}{extra}");
    let app = targets.events(&yaml, database, limit).await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    targets.export(&app, "stored").await;
    app.stop().await;
    targets.server.shutdown().await;
}

#[rstest]
#[case::datadog("datadog", "LITELLM_DD_AGENT_HOST", "127.0.0.1")]
#[case::generic("generic_api", "GENERIC_LOGGER_ENDPOINT", "http://127.0.0.1:1/events")]
#[tokio::test]
async fn server_logger_fills_slot(#[case] name: &str, #[case] key: &str, #[case] value: &str) {
    let mut targets = Destinations::listen().await;
    let (fixture, opened) = open_fixture().await;
    let settings = format!(r#"{{"success_callback":["{name}","vantage"]}}"#);
    Destinations::callbacks(&opened.handle.store, &settings).await;
    close_database(opened).await;
    let mut variables = targets.variables().to_vec();
    variables.extend([("LITELLM_MAX_CALLBACKS", "15"), (key, value)]);
    let app = Gateway::with_database(fixture, CONFIG, &variables).await;
    app.request(FIRST, EXPORT_PATH, "{}", StatusCode::NOT_FOUND)
        .await;
    assert!(targets.uploads.is_empty());
    app.stop().await;
    targets.server.shutdown().await;
}

#[tokio::test]
async fn freed_slot_reuses_yaml_logger() {
    let mut targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}{YAML_SUCCESS}  callbacks: [focus]\n");
    let app = targets.events(&yaml, SUCCESS, "1").await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert_eq!(
        app.started.environment.lock().await["VANTAGE_BASE_URL"],
        targets.stored
    );
    targets.export(&app, "environment").await;
    app.stop().await;
    targets.server.shutdown().await;
}

#[tokio::test]
async fn yaml_uses_database_credentials() {
    let mut targets = Destinations::listen().await;
    let (fixture, opened) = open_fixture().await;
    let store = &opened.handle.store;
    Destinations::callbacks(store, "{}").await;
    let sql = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
        ('environment_variables', jsonb_build_object('VANTAGE_BASE_URL', $1::text,
            'VANTAGE_API_KEY', 'fixture', 'VANTAGE_INTEGRATION_TOKEN', 'local'))"#;
    execute_sql(store, sql, &[&targets.stored]).await;
    close_database(opened).await;
    let yaml = format!("{CONFIG}{YAML_SUCCESS}");
    let variables = [("VANTAGE_BASE_URL", targets.environment.as_str())];
    let app = Gateway::with_database(fixture, &yaml, &variables).await;
    targets.export(&app, "environment").await;
    // Both export entry points use the credentials the engine found on first use.
    let token = app
        .started
        .environment
        .lock()
        .await
        .remove("VANTAGE_INTEGRATION_TOKEN");
    assert_eq!(token.as_deref(), Some("local"));
    let window =
        r#"{"start_time_utc":"2020-01-01T00:00:00Z","end_time_utc":"2100-01-01T00:00:00Z"}"#;
    app.request(FIRST, EXPORT_PATH, window, StatusCode::OK)
        .await;
    assert_eq!(targets.uploads.try_recv().unwrap(), "environment");
    assert!(targets.uploads.is_empty());
    app.stop().await;
    targets.server.shutdown().await;
}

#[tokio::test]
async fn yaml_general_precedes_limits() {
    let mut targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}litellm_settings:\n  callbacks: [vantage]\n");
    let app = targets.events(&yaml, "{}", "0").await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_events(loggers, false);
    targets.export(&app, "environment").await;
    app.stop().await;
    targets.server.shutdown().await;
}

#[tokio::test]
async fn sync_with_environment_reader() {
    let mut targets = Destinations::listen().await;
    let app = targets.events(CONFIG, EMPTY, "100").await;
    let store = &app.started.database.as_ref().unwrap().store;
    set_callbacks(store, SUCCESS).await;
    let mut sync = app.started.model_sync.sync_port.add_deployment();
    // A competing reader holds the mutex during synchronous work. Queued async reads get their turn.
    let contended = poll_fn(|context| {
        let reader = app.started.environment.try_lock();
        let outcome = sync.as_mut().poll(context);
        drop(reader);
        outcome
    });
    timeout(LIMIT, contended).await.unwrap();
    drop(sync);
    assert!(
        app.started
            .vantage_loggers
            .has_registered_in(VantageCallbackList::Success)
    );
    targets.export(&app, "stored").await;
    app.stop().await;
    targets.server.shutdown().await;
}

#[derive(Deserialize)]
struct ListedCallbacks {
    success: Vec<String>,
}

async fn listed_success(app: &Gateway) -> Vec<String> {
    let request = Request::get("/callbacks/list")
        .extension(ConnectInfo(SocketAddr::from(([10, 0, 0, 3], 5000))))
        .header(header::AUTHORIZATION, "Bearer sk-config-master")
        .header("x-forwarded-for", FIRST)
        .body(Body::empty())
        .unwrap();
    let response = timeout(LIMIT, app.router.clone().oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let lists: ListedCallbacks = serde_json::from_slice(&bytes).unwrap();
    lists.success
}

#[tokio::test]
async fn sync_lists_accepted_vantage() {
    let mut targets = Destinations::listen().await;
    let app = targets.events(CONFIG, SUCCESS, "100").await;
    let sync = &app.started.model_sync.sync_port;
    let first = app.started.vantage_loggers.snapshot();
    assert_eq!(first.len(), 1);
    sync.add_deployment().await;
    let listed = listed_success(&app).await;
    assert!(listed.iter().any(|name| name == "vantage"));
    assert!(Arc::ptr_eq(
        &first[0],
        &app.started.vantage_loggers.snapshot()[0]
    ));
    targets.export(&app, "stored").await;
    set_callbacks(&app.started.database.as_ref().unwrap().store, EMPTY).await;
    sync.add_deployment().await;
    assert!(
        !listed_success(&app)
            .await
            .iter()
            .any(|name| name == "vantage")
    );
    drop(first);
    app.stop().await;
    targets.server.shutdown().await;
}

#[tokio::test]
async fn sync_toggles_database_logger() {
    let mut targets = Destinations::listen().await;
    let app = targets.events(CONFIG, SUCCESS, "100").await;
    let loggers = &app.started.vantage_loggers;
    let store = &app.started.database.as_ref().unwrap().store;
    let sync = &app.started.model_sync.sync_port;
    let first = loggers.snapshot();
    assert_eq!(first.len(), 1);
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    assert!(!loggers.has_registered_in(VantageCallbackList::Callbacks));
    targets.export(&app, "stored").await;
    sync.add_deployment().await;
    set_callbacks(store, EMPTY).await;
    app.started
        .config_sync
        .shared
        .config_overlay
        .reload_config()
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first[0], &loggers.snapshot()[0]));
    sync.add_deployment().await;
    assert!(loggers.snapshot().is_empty());
    app.request(FIRST, EXPORT_PATH, "{}", StatusCode::NOT_FOUND)
        .await;
    assert!(targets.uploads.is_empty());
    set_callbacks(store, SUCCESS).await;
    sync.add_deployment().await;
    targets.export(&app, "stored").await;
    drop(first);
    app.stop().await;
    targets.server.shutdown().await;
}

#[rstest]
#[case::yaml_only("{}", false, "")]
#[case::overlap(LIST, true, "")]
#[case::missing_endpoint(
    "{}",
    false,
    "callback_settings:\n  vantage: {callback_type: generic_api, headers: {}}\n"
)]
#[case::missing_headers(
    "{}",
    false,
    "callback_settings:\n  vantage: {callback_type: generic_api, endpoint: http://127.0.0.1:1/events}\n"
)]
#[tokio::test]
async fn yaml_keeps_original_endpoint(
    #[case] database: &str,
    #[case] failure: bool,
    #[case] overrides: &str,
) {
    let mut targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}{YAML_SUCCESS}{overrides}");
    let app = targets.events(&yaml, database, "").await;
    let changes = &app.started.environment;
    assert_eq!(changes.lock().await["VANTAGE_BASE_URL"], targets.stored);
    let loggers = &app.started.vantage_loggers;
    assert_eq!(
        loggers.has_registered_in(VantageCallbackList::Failure),
        failure
    );
    assert_eq!(
        loggers.has_registered_in(VantageCallbackList::AsyncFailure),
        failure
    );
    assert_eq!(loggers.snapshot().len(), 1);
    targets.export(&app, "environment").await;
    let store = &app.started.database.as_ref().unwrap().store;
    set_callbacks(store, "{}").await;
    app.started.model_sync.sync_port.add_deployment().await;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    targets.export(&app, "environment").await;
    app.stop().await;
    targets.server.shutdown().await;
}

#[tokio::test]
async fn bound_job_survives_removal() {
    let mut targets = Destinations::listen().await;
    let handoff = start_handoff(HandoffSetup {
        config: CONFIG,
        environment: &targets.variables(),
        extras: &[Extra::Database],
    })
    .await;
    let inputs = handoff.take_job_inputs().unwrap();
    Destinations::callbacks(&inputs.database.store, SUCCESS).await;
    inputs.deployment_sync.add_deployment().await;
    let exports = &inputs.spend_exports;
    let job = exports.job(SpendExportKind::Vantage).await.unwrap();
    set_callbacks(&inputs.database.store, EMPTY).await;
    inputs.deployment_sync.add_deployment().await;
    assert!(exports.job(SpendExportKind::Vantage).await.is_none());
    timeout(LIMIT, (job.run)()).await.unwrap();
    assert_eq!(targets.uploads.try_recv().unwrap(), "environment");
    assert!(targets.uploads.is_empty());
    drop(job);
    drop(inputs);
    handoff.stop().await;
    targets.server.shutdown().await;
}

async fn delete(app: &Gateway) {
    let request = Request::delete(DELETE_PATH)
        .header(header::AUTHORIZATION, "Bearer sk-config-master")
        .body(Body::empty())
        .unwrap();
    send(&app.router, request).await;
}

fn assert_events(loggers: &VantageLoggers, present: bool) {
    assert_eq!(
        loggers.has_registered_in(VantageCallbackList::Success),
        present
    );
    assert_eq!(
        loggers.has_registered_in(VantageCallbackList::Failure),
        present
    );
    assert_eq!(
        loggers.has_registered_in(VantageCallbackList::AsyncSuccess),
        present
    );
    assert_eq!(
        loggers.has_registered_in(VantageCallbackList::AsyncFailure),
        present
    );
}

// proxy_server.py:5385-5389 skips a scalar even when its text names a compatible logger.
#[tokio::test]
async fn scalar_skips_event_callbacks() {
    let mut targets = Destinations::listen().await;
    let app = targets.boot(CONFIG, r#"{"callbacks":"vantage"}"#).await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_events(loggers, false);
    targets.export(&app, "stored").await;
    delete(&app).await;
    app.request(FIRST, EXPORT_PATH, "{}", StatusCode::NOT_FOUND)
        .await;
    assert!(loggers.snapshot().is_empty());
    assert!(targets.uploads.is_empty());
    app.stop().await;
    targets.server.shutdown().await;
}

// proxy_server.py:7534-7536,11034-11050 keeps the stored logger ahead of the event logger.
#[tokio::test]
async fn stored_precedes_db_events() {
    let mut targets = Destinations::listen().await;
    let app = targets.boot(CONFIG, LIST).await;
    let loggers = &app.started.vantage_loggers;
    assert_events(loggers, true);
    assert_eq!(loggers.snapshot().len(), 2);
    targets.export(&app, "stored").await;
    delete(&app).await;
    assert!(!loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_eq!(loggers.snapshot().len(), 1);
    targets.export(&app, "environment").await;
    app.stop().await;
    targets.server.shutdown().await;
}

// proxy/utils.py:1388-1417 shares the YAML instance with every event list.
#[tokio::test]
async fn yaml_logger_survives_delete() {
    let mut targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}litellm_settings:\n  callbacks: [vantage]\n");
    let app = targets.boot(&yaml, "{}").await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_events(loggers, true);
    assert_eq!(loggers.snapshot().len(), 1);
    targets.export(&app, "environment").await;
    delete(&app).await;
    targets.export(&app, "environment").await;
    app.stop().await;
    targets.server.shutdown().await;
}

async fn routes(handoff: &Handoff) -> Router {
    let startup = handoff.startup.as_ref().unwrap();
    let started = &startup.started;
    let stores = started.outputs().routed_db;
    let settings = VantageRoutesState::database(
        stores.clone(),
        started.config_sync.shared.cipher.settings.clone(),
        Arc::clone(&started.vantage_loggers),
    );
    let state = ExportState {
        settings: settings.clone(),
        stores,
        http: Arc::new(startup.chat.client.clone()),
        environment: Arc::new(started.environment.lock().await.clone()),
    };
    vantage_routes::router(settings)
        .merge(vantage_exports::routes(state))
        .layer(Extension(master_caller()))
}

async fn send(router: &Router, request: Request<Body>) {
    let response = timeout(LIMIT, router.clone().oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

// proxy_server.py:7512-7513,11038-11050 preserves event registrations across a concurrent get_config.
#[tokio::test]
async fn reload_during_registration() {
    let mut targets = Destinations::listen().await;
    let handoff = start_handoff(HandoffSetup {
        config: CONFIG,
        environment: &targets.variables(),
        extras: &[Extra::Database],
    })
    .await;
    let inputs = handoff.take_job_inputs().unwrap();
    targets.seed(&inputs.database.store, LIST).await;
    inputs.deployment_sync.add_deployment().await;
    let job = register_across_reload(&handoff, &inputs).await;
    let app = routes(&handoff).await;
    let export = || Request::post(EXPORT_PATH).body(Body::from("{}")).unwrap();
    send(&app, export()).await;
    assert_eq!(targets.uploads.try_recv().unwrap(), "stored");
    send(
        &app,
        Request::delete(DELETE_PATH).body(Body::empty()).unwrap(),
    )
    .await;
    send(&app, export()).await;
    assert_eq!(targets.uploads.try_recv().unwrap(), "environment");
    timeout(LIMIT, (job.run)()).await.unwrap();
    drop(job);
    assert_eq!(targets.uploads.try_recv().unwrap(), "stored");
    drop(app);
    drop(inputs);
    handoff.stop().await;
    targets.server.shutdown().await;
}

async fn register_across_reload(handoff: &Handoff, inputs: &BackgroundJobInputs) -> ExportJob {
    let exports = &inputs.spend_exports;
    let shared = &handoff.started().config_sync.shared;
    assert!(shared.live_config.lock().await.store_model_in_db);
    let clear = r#"DELETE FROM "LiteLLM_Config" WHERE param_name = 'litellm_settings'"#;
    execute_sql(&inputs.database.store, clear, &[]).await;
    yield_now().await;
    // Poll both operations before yielding so registration sees the preceding deployment snapshot.
    let mut reload = shared.config_overlay.reload_config();
    assert!(reload.as_mut().now_or_never().is_none());
    let mut setup = exports.setup();
    assert!(setup.as_mut().now_or_never().is_none());
    assert_events(&handoff.started().vantage_loggers, true);
    let loaded = timeout(LIMIT, reload).await.unwrap().unwrap();
    assert!(
        loaded
            .values
            .get("litellm_settings")
            .and_then(|row| row.get("callbacks"))
            .is_none()
    );
    assert_eq!(setup.await.vantage, VantageSetup::InDatabase);
    exports.register_vantage_from_db().await;
    exports.job(SpendExportKind::Vantage).await.unwrap()
}
