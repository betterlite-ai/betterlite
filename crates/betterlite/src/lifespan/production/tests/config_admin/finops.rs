use std::collections::BTreeSet;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Path};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::post;
use axum::{Extension, Router};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::{CallbackList as RegistryList, CallbackPhase};
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::decisions::Json;
use betterlite_server::spend::callbacks::logger::CALLBACK_NAME as COST_LOGGER;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use betterlite_server_spend::finops::vantage_exports::{self, EXPORT_PATH, ExportState};
use betterlite_server_spend::finops::vantage_routes::{self, DELETE_PATH, VantageRoutesState};
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rstest::rstest;
use serde::Deserialize;
use tokio::fs;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::{JoinSet, yield_now};
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::super::lifespan_cases::close_database;
use super::super::support::{execute_sql, open_fixture};
use super::{CALLBACKS, CONFIG, FIRST, Gateway};
use crate::background_jobs::BackgroundJobInputs;
use crate::background_jobs::bodies::finops::setup::admission::occupied;
use crate::background_jobs::ports::{ExportJob, SpendExportKind, VantageSetup};
use crate::deployment_sync::callback_lists::RegistryCallbackLists;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackEvent, CallbackList, CallbackLists as _, CallbackSetting,
};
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
const LIMIT: Duration = Duration::from_secs(10);
const FIFTEEN: (&str, &str) = ("LITELLM_MAX_CALLBACKS", "15");
const SOON: &str = "environment_variables:\n  FOCUS_CRON_OFFSET: soon\n";
const OFFSET: &str = r#"UPDATE "LiteLLM_Config"
    SET param_value = param_value || jsonb_build_object('FOCUS_CRON_OFFSET', $1::text)
    WHERE param_name = 'environment_variables'"#;

#[derive(Deserialize)]
struct WebhookEvent {
    id: String,
}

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
        let webhook = sender.clone();
        let events = post(move |headers: HeaderMap, body: String| {
            let delivered = webhook.clone();
            async move {
                assert_eq!(headers["x-callback"], "generic");
                let [event]: [WebhookEvent; 1] = serde_json::from_str(&body).unwrap();
                delivered.try_send(event.id).unwrap();
                StatusCode::OK
            }
        });
        let route = post(move |Path(destination): Path<String>| {
            let sent = sender.clone();
            async move {
                sent.try_send(destination).unwrap();
                StatusCode::OK
            }
        });
        let app = Router::new()
            .route("/environment/events", events)
            .route("/{destination}/v2/integrations/local/costs.csv", route);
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

    async fn events(&self, yaml: &str, settings: &str, extra: &[(&str, &str)]) -> Gateway {
        let (fixture, opened) = open_fixture().await;
        let store = &opened.handle.store;
        Self::callbacks(store, settings).await;
        let sql = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
            ('environment_variables', jsonb_build_object('vantage_base_url', $1::text))"#;
        execute_sql(store, sql, &[&self.stored]).await;
        close_database(opened).await;
        let variables = [&self.variables()[..], extra].concat();
        Gateway::with_database(fixture, yaml, &variables).await
    }

    // The database names sync after the server starts, with FOCUS_CRON_OFFSET=5 from the database.
    async fn crowded(&self, yaml: &str, db: &str, env: &[(&str, &str)], taken: usize) -> Gateway {
        let app = self.events(yaml, "{}", env).await;
        crowd(&app.started.callbacks, taken);
        let store = &app.started.database.as_ref().unwrap().store;
        set_callbacks(store, db).await;
        execute_sql(store, OFFSET, &[&"5"]).await;
        app.started.model_sync.sync_port.add_deployment().await;
        app
    }

    async fn mcp_only(&self) -> Gateway {
        let app = self.events(CONFIG, EMPTY, &[]).await;
        // Publish the supported objects before the database starts requesting Vantage.
        app.set_general_row(r#"{"supported_db_objects":["mcp"]}"#)
            .await;
        let overlay = &app.started.config_sync.shared.config_overlay;
        let loaded = overlay.reload_config().await.unwrap();
        let objects = &loaded.values["general_settings"]["supported_db_objects"];
        assert_eq!(objects.as_array().unwrap().as_slice(), ["mcp"]);
        set_callbacks(&app.started.database.as_ref().unwrap().store, SUCCESS).await;
        app
    }

    async fn export(&mut self, app: &Gateway, destination: &str) {
        app.request(FIRST, EXPORT_PATH, "{}", StatusCode::OK).await;
        assert_eq!(self.uploads.try_recv().unwrap(), destination);
        assert!(self.uploads.is_empty());
    }

    async fn refused(&self, app: &Gateway) {
        app.request(FIRST, EXPORT_PATH, "{}", StatusCode::NOT_FOUND)
            .await;
        assert!(self.uploads.is_empty());
    }

    async fn close(mut self, app: Gateway) {
        app.stop().await;
        self.server.shutdown().await;
    }

    fn webhook_config(&self, setting: &str) -> String {
        GENERIC_VANTAGE
            .replace("http://127.0.0.1:1", &self.environment)
            .replace("success_callback", setting)
    }

    async fn webhook(&mut self, app: &Gateway, id: &str) {
        let registry = app.started.callbacks.read().unwrap();
        let callbacks = registry.loggers(CallbackPhase::Success);
        drop(registry);
        let mut hooks = callbacks
            .iter()
            .filter(|logger| logger.callback_name() == "generic_api");
        let hook = hooks.next().unwrap();
        assert!(hooks.next().is_none());
        let mut payload: StandardLoggingPayload = serde_json::from_str(r#"{
            "id":"call","trace_id":"trace","session_id":"session","call_type":"completion",
            "response_cost":0,"status":"success",
            "status_fields":{"llm_api_status":"success","guardrail_status":"not_run"},
            "total_tokens":3,"prompt_tokens":2,"completion_tokens":1,
            "startTime":1,"endTime":2,"completionStartTime":1,"response_time":1,
            "model_map_information":{},"model":"gpt-4o","api_base":"http://localhost",
            "metadata":{},"saved_cache_cost":0,"request_tags":[],"model_parameters":{},"hidden_params":{}
        }"#).unwrap();
        payload.id = id.to_owned();
        let event = Arc::new(LoggerEvent {
            payload: Arc::new(payload),
            dynamic_params: Arc::new(Json::Object(IndexMap::new())),
            litellm_metadata: Arc::new(IndexMap::new()),
            stream: false,
            guardrail_snapshot: None,
        });
        let logged = timeout(LIMIT, hook.async_log_success_event(event));
        logged.await.unwrap().unwrap();
        let delivered = timeout(LIMIT, self.uploads.recv()).await.unwrap();
        assert_eq!(delivered.unwrap(), id);
        assert!(self.uploads.is_empty());
    }
}

async fn set_callbacks(store: &PostgresStore, settings: &str) {
    let sql = r#"UPDATE "LiteLLM_Config" SET param_value = $1::text::jsonb
        WHERE param_name = 'litellm_settings'"#;
    execute_sql(store, sql, &[&settings]).await;
}

#[rstest]
#[case::general("callbacks")]
#[case::success("success_callback")]
#[tokio::test]
async fn webhook_and_vantage_coexist(#[case] setting: &str) {
    let mut targets = Destinations::listen().await;
    let hook = targets.webhook_config(setting);
    let yaml = format!("{CONFIG}environment_variables:\n  DEFAULT_BATCH_SIZE: '1'\n{hook}");
    let app = targets.events(&yaml, SUCCESS, &[]).await;
    let store = &app.started.database.as_ref().unwrap().store;
    let sync = &app.started.model_sync.sync_port;
    targets.webhook(&app, "startup").await;
    targets.export(&app, "stored").await;
    sync.add_deployment().await;
    targets.webhook(&app, "resync").await;
    targets.export(&app, "stored").await;
    set_callbacks(store, EMPTY).await;
    sync.add_deployment().await;
    targets.export(&app, "stored").await;
    // Sync reads names from both sources, while the webhook keeps its startup settings.
    let (without_names, _) = yaml.split_once("litellm_settings:").unwrap();
    fs::write(app.directory.path().join("config.yaml"), without_names)
        .await
        .unwrap();
    sync.add_deployment().await;
    targets.webhook(&app, "removed").await;
    targets.refused(&app).await;
    set_callbacks(store, SUCCESS).await;
    sync.add_deployment().await;
    targets.webhook(&app, "restored").await;
    targets.export(&app, "stored").await;
    set_callbacks(store, EMPTY).await;
    sync.add_deployment().await;
    targets.webhook(&app, "removed-again").await;
    targets.close(app).await;
}

#[rstest]
#[case::models_skipped(None)]
#[case::generic_override(Some(GENERIC_VANTAGE))]
#[tokio::test]
async fn unregistered_cannot_export(#[case] webhook: Option<&str>) {
    let mut targets = Destinations::listen().await;
    let app = if let Some(callbacks) = webhook {
        let base = CONFIG.replace("store_model_in_db: true", "store_model_in_db: false");
        let config = format!("{base}{callbacks}");
        let gateway = targets.events(&config, "{}", &[]).await;
        let listed = listed_callbacks(&gateway).await;
        assert!(listed.success.iter().any(|name| name == "GenericAPILogger"));
        gateway
    } else {
        targets.mcp_only().await
    };
    let overlay = &app.started.config_sync.shared.config_overlay;
    let loaded = overlay.reload_config().await.unwrap();
    let setting = &loaded.values["litellm_settings"]["success_callback"];
    let names = setting.as_array().unwrap();
    assert!(names.iter().any(|name| name == "vantage"));
    if webhook.is_none() {
        app.started.model_sync.sync_port.add_deployment().await;
    }
    assert!(app.started.vantage_loggers.snapshot().is_empty());
    assert_events(&app.started.vantage_loggers, [false; 4]);
    targets.refused(&app).await;
    if webhook.is_none() {
        app.set_general_row(r#"{"supported_db_objects":["models"]}"#)
            .await;
        overlay.reload_config().await.unwrap();
        app.started.model_sync.sync_port.add_deployment().await;
        targets.export(&app, "stored").await;
    }
    targets.close(app).await;
}

#[tokio::test]
async fn yaml_uses_database_credentials() {
    let mut targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}{YAML_SUCCESS}");
    let variables = [("VANTAGE_BASE_URL", targets.environment.as_str())];
    let app = Gateway::start(&yaml, &variables).await;
    let environment = &app.started.environment;
    let initial = environment.lock().await;
    assert!(!initial.contains_key("VANTAGE_API_KEY"));
    assert!(!initial.contains_key("VANTAGE_INTEGRATION_TOKEN"));
    drop(initial);
    let store = &app.started.database.as_ref().unwrap().store;
    Destinations::callbacks(store, "{}").await;
    let sql = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
        ('environment_variables', jsonb_build_object('VANTAGE_BASE_URL', $1::text,
            'VANTAGE_API_KEY', 'fixture', 'VANTAGE_INTEGRATION_TOKEN', 'local'))"#;
    execute_sql(store, sql, &[&targets.stored]).await;
    let overlay = &app.started.config_sync.shared.config_overlay;
    overlay.reload_config().await.unwrap();
    assert_eq!(environment.lock().await["VANTAGE_BASE_URL"], targets.stored);
    targets.export(&app, "environment").await;
    // Both export entry points use the credentials the engine found on first use.
    let token = environment.lock().await.remove("VANTAGE_INTEGRATION_TOKEN");
    assert_eq!(token.as_deref(), Some("local"));
    let window =
        r#"{"start_time_utc":"2020-01-01T00:00:00Z","end_time_utc":"2100-01-01T00:00:00Z"}"#;
    app.request(FIRST, EXPORT_PATH, window, StatusCode::OK)
        .await;
    assert_eq!(targets.uploads.try_recv().unwrap(), "environment");
    assert!(targets.uploads.is_empty());
    targets.close(app).await;
}

#[tokio::test]
async fn sync_with_environment_reader() {
    let mut targets = Destinations::listen().await;
    let app = targets.events(CONFIG, EMPTY, &[]).await;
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
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    targets.export(&app, "stored").await;
    targets.close(app).await;
}

#[derive(Deserialize)]
struct ListedCallbacks {
    success: Vec<String>,
    failure: Vec<String>,
    success_and_failure: Vec<String>,
}

#[derive(Deserialize)]
struct AdminCallbacks {
    callbacks: Vec<CallbackRow>,
}

#[derive(Deserialize)]
struct CallbackRow {
    name: String,
    #[serde(rename = "type")]
    callback_type: String,
    #[serde(default)]
    read_only: bool,
}

async fn listed_callbacks(app: &Gateway) -> ListedCallbacks {
    let request = Request::get("/callbacks/list")
        .extension(ConnectInfo(SocketAddr::from(([10, 0, 0, 3], 5000))))
        .header(header::AUTHORIZATION, "Bearer sk-config-master")
        .header("x-forwarded-for", FIRST)
        .body(Body::empty())
        .unwrap();
    let sent = timeout(LIMIT, app.router.clone().oneshot(request));
    let response = sent.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[rstest]
#[case::success(
    CallbackSetting::SuccessCallback,
    r#"{"failure_callback":["vantage"]}"#
)]
#[case::failure(CallbackSetting::FailureCallback, SUCCESS)]
#[case::general(CallbackSetting::Callbacks, SUCCESS)]
#[tokio::test]
async fn webhook_listing_uses_class(#[case] setting: CallbackSetting, #[case] database: &str) {
    let targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}{}", targets.webhook_config(setting.name()));
    let app = targets.events(&yaml, database, &[]).await;
    // The resolved settings request both Vantage events independently of the startup webhook.
    assert_events(&app.started.vantage_loggers, [true; 4]);
    let listed = listed_callbacks(&app).await;
    let webhook = String::from("GenericAPILogger");
    let vantage = String::from("vantage");
    let in_success = listed.success.contains(&webhook);
    assert_eq!(in_success, setting == CallbackSetting::SuccessCallback);
    let in_failure = listed.failure.contains(&webhook);
    assert_eq!(in_failure, setting == CallbackSetting::FailureCallback);
    let in_both = listed.success_and_failure.contains(&webhook);
    assert_eq!(in_both, setting == CallbackSetting::Callbacks);
    assert!(!listed.success.contains(&vantage));
    assert!(!listed.failure.contains(&vantage));
    assert!(listed.success_and_failure.contains(&vantage));
    assert_admin_rows(&app).await;
    targets.close(app).await;
}

async fn admin_callbacks(app: &Gateway) -> AdminCallbacks {
    let body = app.request(FIRST, CALLBACKS, "", StatusCode::OK).await;
    serde_json::from_slice(&body).unwrap()
}

async fn assert_admin_rows(app: &Gateway) {
    let admin = admin_callbacks(app).await;
    let rows = admin.callbacks.iter().filter(|row| row.name == "vantage");
    let configured: Vec<bool> = rows.map(|row| row.read_only).collect();
    assert_eq!(configured, [false, false]);
    let hidden = |row: &CallbackRow| row.name == "GenericAPILogger" || row.name == "generic_api";
    assert!(!admin.callbacks.iter().any(hidden));
}

#[rstest]
#[case::plain("", None)]
#[case::named_webhook(
    "environment_variables:
  SUMOLOGIC_WEBHOOK_URL: http://127.0.0.1:1/events
litellm_settings:
  failure_callback: [sumologic]
",
    Some("sumologic")
)]
#[case::rubrik(
    "environment_variables:
  RUBRIK_WEBHOOK_URL: http://127.0.0.1:1/events
  RUBRIK_API_KEY: fixture
litellm_settings:
  failure_callback: [rubrik]
",
    Some("rubrik")
)]
#[tokio::test]
async fn plain_name_remains_until_sync(#[case] yaml: &str, #[case] webhook: Option<&str>) {
    let targets = Destinations::listen().await;
    let settings = r#"{"success_callback":["vantage","GenericAPILogger"]}"#;
    let config = format!("{CONFIG}{yaml}");
    let app = targets.events(&config, settings, &[]).await;
    let name = String::from("GenericAPILogger");
    let generic = |row: &CallbackRow| row.name == name;
    let initial = admin_callbacks(&app).await;
    let configured = initial.callbacks.into_iter().find(generic).unwrap();
    assert_eq!(configured.callback_type, "success");
    assert!(!configured.read_only);

    // The admin route reloads settings while the live registry still holds the plain name.
    set_callbacks(&app.started.database.as_ref().unwrap().store, SUCCESS).await;
    let before = admin_callbacks(&app).await;
    if let Some(alias) = webhook {
        assert_named_webhook(&app, &before, alias);
        assert!(!before.callbacks.iter().any(generic));
    } else {
        let row = before.callbacks.into_iter().find(generic).unwrap();
        assert_eq!(row.callback_type, "success");
        assert!(row.read_only);
    }
    let pending = listed_callbacks(&app).await;
    assert!(pending.success.contains(&name));
    assert_eq!(pending.failure.contains(&name), webhook.is_some());

    app.started.model_sync.sync_port.add_deployment().await;
    let after = admin_callbacks(&app).await;
    assert!(!after.callbacks.iter().any(generic));
    let synced = listed_callbacks(&app).await;
    assert!(!synced.success.contains(&name));
    assert_eq!(synced.failure.contains(&name), webhook.is_some());
    targets.close(app).await;
}

fn assert_named_webhook(app: &Gateway, admin: &AdminCallbacks, alias: &str) {
    let registry = app.started.callbacks.read().unwrap();
    let fails = registry.loggers(CallbackPhase::Failure);
    drop(registry);
    assert!(fails.iter().any(|logger| logger.callback_name() == alias));
    let rows = &admin.callbacks;
    let configured = rows.iter().find(|row| row.name == alias).unwrap();
    assert_eq!(configured.callback_type, "failure");
    assert!(!configured.read_only);
}

#[tokio::test]
async fn sync_lists_accepted_vantage() {
    let mut targets = Destinations::listen().await;
    let app = targets.events(CONFIG, SUCCESS, &[]).await;
    let sync = &app.started.model_sync.sync_port;
    let first = app.started.vantage_loggers.snapshot();
    assert_eq!(first.len(), 1);
    let name = String::from("vantage");
    assert!(listed_callbacks(&app).await.success.contains(&name));
    sync.add_deployment().await;
    assert!(listed_callbacks(&app).await.success.contains(&name));
    let again = app.started.vantage_loggers.snapshot();
    assert!(Arc::ptr_eq(&first[0], &again[0]));
    targets.export(&app, "stored").await;
    set_callbacks(&app.started.database.as_ref().unwrap().store, EMPTY).await;
    sync.add_deployment().await;
    assert!(!listed_callbacks(&app).await.success.contains(&name));
    drop(first);
    targets.close(app).await;
}

#[tokio::test]
async fn sync_retries_invalid_offset() {
    let mut targets = Destinations::listen().await;
    let app = targets.events(CONFIG, EMPTY, &[]).await;
    let store = &app.started.database.as_ref().unwrap().store;
    let sync = &app.started.model_sync.sync_port;
    let vantage = String::from("vantage");
    let environment = &app.started.environment;
    set_callbacks(store, SUCCESS).await;
    execute_sql(store, OFFSET, &[&"soon"]).await;
    sync.add_deployment().await;
    assert_eq!(environment.lock().await["FOCUS_CRON_OFFSET"], "soon");
    let rejected = listed_callbacks(&app).await;
    assert!(!rejected.success.contains(&vantage));
    assert!(!rejected.failure.contains(&vantage));
    assert!(!rejected.success_and_failure.contains(&vantage));
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.snapshot().is_empty());
    targets.refused(&app).await;

    execute_sql(store, OFFSET, &[&"5"]).await;
    sync.add_deployment().await;
    assert_eq!(environment.lock().await["FOCUS_CRON_OFFSET"], "5");
    assert!(listed_callbacks(&app).await.success.contains(&vantage));
    assert_events(loggers, [true, true, false, false]);
    targets.export(&app, "stored").await;
    targets.close(app).await;
}

#[tokio::test]
async fn sync_toggles_database_logger() {
    let mut targets = Destinations::listen().await;
    let app = targets.events(CONFIG, SUCCESS, &[]).await;
    let loggers = &app.started.vantage_loggers;
    let store = &app.started.database.as_ref().unwrap().store;
    let sync = &app.started.model_sync.sync_port;
    let first = loggers.snapshot();
    assert_eq!(first.len(), 1);
    assert_events(loggers, [true, true, false, false]);
    assert!(!loggers.has_registered_in(VantageCallbackList::Callbacks));
    targets.export(&app, "stored").await;
    sync.add_deployment().await;
    set_callbacks(store, EMPTY).await;
    let overlay = &app.started.config_sync.shared.config_overlay;
    overlay.reload_config().await.unwrap();
    assert!(Arc::ptr_eq(&first[0], &loggers.snapshot()[0]));
    sync.add_deployment().await;
    assert!(loggers.snapshot().is_empty());
    targets.refused(&app).await;
    set_callbacks(store, SUCCESS).await;
    sync.add_deployment().await;
    assert!(Arc::ptr_eq(&first[0], &loggers.snapshot()[0]));
    targets.export(&app, "stored").await;
    drop(first);
    targets.close(app).await;
}

#[tokio::test]
async fn sync_retains_failure() {
    let mut targets = Destinations::listen().await;
    let overlapping = r#"{"callbacks":["vantage"],"failure_callback":["vantage"]}"#;
    let app = targets.events(CONFIG, overlapping, &[]).await;
    let store = &app.started.database.as_ref().unwrap().store;
    let sync = &app.started.model_sync.sync_port;
    let loggers = &app.started.vantage_loggers;
    let first = loggers.snapshot();
    assert_eq!(first.len(), 1);
    let name = String::from("vantage");
    let listed = listed_callbacks(&app).await;
    assert!(listed.success_and_failure.contains(&name));
    assert_events(loggers, [true; 4]);
    assert!(!loggers.has_registered_in(VantageCallbackList::Callbacks));
    set_callbacks(store, r#"{"failure_callback":["vantage"]}"#).await;
    sync.add_deployment().await;
    assert!(listed_callbacks(&app).await.failure.contains(&name));
    assert_events(loggers, [false, false, true, true]);
    assert!(Arc::ptr_eq(&first[0], &loggers.snapshot()[0]));
    targets.export(&app, "stored").await;
    set_callbacks(store, r#"{"failure_callback":["focus"]}"#).await;
    sync.add_deployment().await;
    assert!(!listed_callbacks(&app).await.failure.contains(&name));
    assert!(loggers.snapshot().is_empty());
    targets.refused(&app).await;
    drop(first);
    targets.close(app).await;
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
    let app = targets.events(&yaml, database, &[]).await;
    let changes = &app.started.environment;
    assert_eq!(changes.lock().await["VANTAGE_BASE_URL"], targets.stored);
    let listed = listed_callbacks(&app).await;
    let vantage = String::from("vantage");
    assert_eq!(listed.success_and_failure.contains(&vantage), failure);
    let loggers = &app.started.vantage_loggers;
    assert_events(loggers, [true, true, failure, failure]);
    assert_eq!(loggers.snapshot().len(), 1);
    targets.export(&app, "environment").await;
    let store = &app.started.database.as_ref().unwrap().store;
    set_callbacks(store, "{}").await;
    app.started.model_sync.sync_port.add_deployment().await;
    let remaining = listed_callbacks(&app).await;
    assert!(remaining.success.iter().any(|name| name == "vantage"));
    assert_events(loggers, [true, true, false, false]);
    targets.export(&app, "environment").await;
    targets.close(app).await;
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
    send(&app.router, request, StatusCode::OK).await;
}

// The expected registration in Success, AsyncSuccess, Failure and AsyncFailure.
fn assert_events(loggers: &VantageLoggers, expected: [bool; 4]) {
    let lists = [
        VantageCallbackList::Success,
        VantageCallbackList::AsyncSuccess,
        VantageCallbackList::Failure,
        VantageCallbackList::AsyncFailure,
    ];
    assert_eq!(lists.map(|list| loggers.has_registered_in(list)), expected);
}

// proxy_server.py:5385-5389 skips a scalar even when its text names a compatible logger.
#[tokio::test]
async fn scalar_skips_event_callbacks() {
    let mut targets = Destinations::listen().await;
    let app = targets.boot(CONFIG, r#"{"callbacks":"vantage"}"#).await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_events(loggers, [false; 4]);
    targets.export(&app, "stored").await;
    delete(&app).await;
    targets.refused(&app).await;
    assert!(loggers.snapshot().is_empty());
    targets.close(app).await;
}

// proxy_server.py:7534-7536,11034-11050 keeps the stored logger ahead of the event logger.
#[tokio::test]
async fn stored_precedes_db_events() {
    let mut targets = Destinations::listen().await;
    let app = targets.boot(CONFIG, LIST).await;
    let loggers = &app.started.vantage_loggers;
    assert_events(loggers, [true; 4]);
    assert_eq!(loggers.snapshot().len(), 2);
    targets.export(&app, "stored").await;
    delete(&app).await;
    assert!(!loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_eq!(loggers.snapshot().len(), 1);
    targets.export(&app, "environment").await;
    targets.close(app).await;
}

// proxy/utils.py:1388-1417 shares the YAML instance with every event list.
#[tokio::test]
async fn yaml_logger_survives_delete() {
    let mut targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}litellm_settings:\n  callbacks: [vantage]\n");
    let app = targets.boot(&yaml, "{}").await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_events(loggers, [true; 4]);
    assert_eq!(loggers.snapshot().len(), 1);
    targets.export(&app, "environment").await;
    delete(&app).await;
    targets.export(&app, "environment").await;
    targets.close(app).await;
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

async fn send(router: &Router, request: Request<Body>, status: StatusCode) {
    let response = timeout(LIMIT, router.clone().oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), status);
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
    send(&app, export(), StatusCode::OK).await;
    assert_eq!(targets.uploads.try_recv().unwrap(), "stored");
    let delete = Request::delete(DELETE_PATH).body(Body::empty()).unwrap();
    send(&app, delete, StatusCode::OK).await;
    send(&app, export(), StatusCode::OK).await;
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
    assert_events(&handoff.started().vantage_loggers, [true; 4]);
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

struct Filler(&'static str);

impl CallbackLogger for Filler {
    fn callback_name(&self) -> &str {
        self.0
    }
}

// A logger standing in for one of class `class` in a registry list
fn stand_in(
    registry: &Arc<RwLock<CallbackRegistry>>,
    class: &'static str,
    attributes: IndexMap<String, Attribute>,
    list: RegistryList,
) -> Registration {
    let identity = CallbackIdentity {
        class_name: class.to_owned(),
        attributes,
    };
    let sink = CallbackSink::Logger(Arc::new(Filler(class)));
    registry.write().unwrap().register(identity, sink, list)
}

// app::start skips spend::start here, so _ProxyDBLogger joins the general and success lists as spend startup registers it, then fillers holding a synchronous and an asynchronous slot raise each event list to `taken`.
fn crowd(registry: &Arc<RwLock<CallbackRegistry>>, taken: usize) {
    for list in [RegistryList::Callbacks, RegistryList::Success] {
        let _registered = stand_in(registry, COST_LOGGER, IndexMap::new(), list);
    }
    let lists = RegistryCallbackLists::new(Arc::clone(registry));
    let count = |event| occupied(&lists.entries(), event, usize::MAX, 0, &BTreeSet::new());
    for (mapped, event) in [
        (RegistryList::Success, CallbackEvent::Success),
        (RegistryList::Failure, CallbackEvent::Failure),
    ] {
        let [sync, asynchronous] = count(event);
        for slot in sync.min(asynchronous)..taken {
            let number = Attribute::Integer(i64::try_from(slot).unwrap());
            let attributes = IndexMap::from([("slot".to_owned(), number)]);
            let registered = stand_in(registry, "filler", attributes, mapped);
            assert_eq!(registered, Registration::Registered);
        }
        assert!(count(event).iter().all(|&held| held >= taken));
    }
}

async fn crowded_out(yaml: &str, db: &str, env: &[(&str, &str)], taken: usize) {
    let targets = Destinations::listen().await;
    let app = targets.crowded(yaml, db, env, taken).await;
    assert!(app.started.vantage_loggers.snapshot().is_empty());
    targets.refused(&app).await;
    targets.close(app).await;
}

#[tokio::test]
async fn athina_leaves_async_slot() {
    let mut targets = Destinations::listen().await;
    let db = r#"{"success_callback":["athina","vantage"]}"#;
    let app = targets.crowded(CONFIG, db, &[FIFTEEN], 14).await;
    assert_events(&app.started.vantage_loggers, [false, true, false, false]);
    targets.export(&app, "stored").await;
    targets.close(app).await;
}

#[tokio::test]
async fn pointfive_fills_both_slots() {
    let env = [FIFTEEN, ("POINTFIVE_API_KEY", "fixture")];
    let db = r#"{"success_callback":["pointfive","vantage"]}"#;
    crowded_out(CONFIG, db, &env, 14).await;
}

#[tokio::test]
async fn otel_v2_fills_both_slots() {
    let env = [FIFTEEN, ("LITELLM_OTEL_V2", "true")];
    let db = r#"{"success_callback":["otel","vantage"]}"#;
    crowded_out(CONFIG, db, &env, 14).await;
}

#[tokio::test]
async fn failed_yaml_leaves_cost_slots() {
    let targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}{SOON}litellm_settings:\n  callbacks: [vantage]\n");
    let env = [("LITELLM_MAX_CALLBACKS", "3")];
    let app = targets.crowded(&yaml, LIST, &env, 0).await;
    // Vantage took no slot, so the lists still hold what the sync counted, the cost logger among them.
    let entries = RegistryCallbackLists::new(Arc::clone(&app.started.callbacks)).entries();
    let cost = |(list, entry): &(CallbackList, CallbackEntry)| {
        *list == CallbackList::AsyncSuccessCallback && entry.class() == COST_LOGGER
    };
    assert!(entries.iter().any(cost));
    let held = |event| occupied(&entries, event, 3, 0, &BTreeSet::new());
    let [success, failure] = [CallbackEvent::Success, CallbackEvent::Failure].map(held);
    assert!(success.iter().chain(&failure).all(|&count| count >= 3));
    assert!(app.started.vantage_loggers.snapshot().is_empty());
    targets.refused(&app).await;
    targets.close(app).await;
}

#[tokio::test]
async fn zero_limit_refuses_yaml() {
    let targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}{YAML_SUCCESS}");
    let env = [("LITELLM_MAX_CALLBACKS", "0")];
    let app = targets.events(&yaml, "{}", &env).await;
    assert!(app.started.vantage_loggers.snapshot().is_empty());
    targets.refused(&app).await;
    targets.close(app).await;
}

#[tokio::test]
async fn failure_name_frees_next_sync() {
    let mut targets = Destinations::listen().await;
    let yaml = format!("{CONFIG}{SOON}litellm_settings:\n  failure_callback: [vantage]\n");
    let db = r#"{"failure_callback":["vantage"]}"#;
    let env = [("LITELLM_MAX_CALLBACKS", "1")];
    // The YAML name and the budget limiter fill both lists, and the YAML name Vantage replaces still leaves the synchronous list.
    let app = targets.crowded(&yaml, db, &env, 0).await;
    let registry = app.started.callbacks.read().unwrap();
    assert!(registry.list_identities(RegistryList::Failure).is_empty());
    drop(registry);
    assert!(app.started.vantage_loggers.snapshot().is_empty());
    targets.refused(&app).await;
    app.started.model_sync.sync_port.add_deployment().await;
    let loggers = &app.started.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    targets.export(&app, "stored").await;
    targets.close(app).await;
}

#[tokio::test]
async fn focus_fills_failure_slots() {
    let mut targets = Destinations::listen().await;
    let environment = [&targets.variables()[..], &[FIFTEEN][..]].concat();
    let handoff = start_handoff(HandoffSetup {
        config: CONFIG,
        environment: &environment,
        extras: &[Extra::Database],
    })
    .await;
    let inputs = handoff.take_job_inputs().unwrap();
    crowd(&handoff.started().callbacks, 14);
    let db = r#"{"failure_callback":["focus","vantage"]}"#;
    Destinations::callbacks(&inputs.database.store, db).await;
    // The shared resolver is not installed yet, so Focus cannot build but still takes both slots.
    inputs.deployment_sync.add_deployment().await;
    assert_events(&handoff.started().vantage_loggers, [false; 4]);
    let export = Request::post(EXPORT_PATH).body(Body::from("{}")).unwrap();
    send(&routes(&handoff).await, export, StatusCode::NOT_FOUND).await;
    assert!(targets.uploads.is_empty());
    drop(inputs);
    handoff.stop().await;
    targets.server.shutdown().await;
}
