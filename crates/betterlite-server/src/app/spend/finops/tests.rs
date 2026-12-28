#![cfg(test)]

use std::collections::BTreeMap;
use std::str;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_postgres_fixture::connection::{PostgresFixture, RandomDatabaseName};
use betterlite_postgres_fixture::seed::FixtureSeed;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_fields::ports::object_entries;
use betterlite_server_spend::finops::focus::error::ScheduleError;
use betterlite_server_spend::finops::focus::export_schedule::ScheduleTrigger;
use betterlite_server_spend::finops::vantage::error::VantageExportError;
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app;
use crate::routes::tests::{router, state_for, state_over};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::shared_from_startup;
use crate::state::{ServerState, logging_wiring};

const VANTAGE_INIT: &str = r#"{"api_key":"test-key","integration_token":"local-token"}"#;
const CLOUD_INIT: &str = r#"{"api_key":"test-key","connection_id":"local-connection"}"#;

#[rstest]
#[case::vantage_read("GET", "/vantage/settings", "")]
#[case::vantage_write("PUT", "/vantage/settings", r#"{"integration_token":"local-token"}"#)]
#[case::vantage_init("POST", "/vantage/init", VANTAGE_INIT)]
#[case::vantage_preview("POST", "/vantage/dry-run", "{}")]
#[case::vantage_export("POST", "/vantage/export", "{}")]
#[case::vantage_delete("DELETE", "/vantage/delete", "")]
#[case::cloudzero_read("GET", "/cloudzero/settings", "")]
#[case::cloudzero_write("PUT", "/cloudzero/settings", r#"{"timezone":"UTC"}"#)]
#[case::cloudzero_init("POST", "/cloudzero/init", CLOUD_INIT)]
#[case::cloudzero_preview("POST", "/cloudzero/dry-run", "{}")]
#[case::cloudzero_export("POST", "/cloudzero/export", "{}")]
#[case::cloudzero_delete("DELETE", "/cloudzero/delete", "")]
#[tokio::test]
async fn mount_authenticated_routes(#[case] method: &str, #[case] path: &str, #[case] body: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-admin}")
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let request = || {
        Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
    };
    let denied = app
        .clone()
        .oneshot(request().body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let authorized = request()
        .header("authorization", "Bearer sk-admin")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.oneshot(authorized).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers()["content-type"], "application/json");
}

#[rstest]
#[case::version("/v1/vantage/export")]
#[case::openai("/openai/v1/cloudzero/export")]
#[case::provider("/custom/v1/vantage/dry-run")]
#[case::extra("/cloudzero/extra")]
#[tokio::test]
async fn mount_rejects_aliases(#[case] path: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-admin}")
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let request = Request::post(path)
        .header("authorization", "Bearer sk-admin")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}

#[derive(Default)]
struct FakeVantageLogger {
    exported: AtomicBool,
}

impl VantageExportLogger for FakeVantageLogger {
    fn registration_identity(&self) -> CallbackIdentity {
        CallbackIdentity {
            class_name: "VantageLogger".to_owned(),
            attributes: IndexMap::new(),
        }
    }

    fn scheduler_trigger(&self) -> Result<ScheduleTrigger, ScheduleError> {
        Ok(ScheduleTrigger::Interval { seconds: 30 })
    }

    fn initialize_focus_export_job(&self) -> BoxFuture<'_, Result<(), VantageExportError>> {
        Box::pin(async { Ok(()) })
    }

    fn export_usage_data(
        &self,
        _limit: Option<i64>,
        _start_time_utc: Option<DateTime<Utc>>,
        _end_time_utc: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, Result<(), VantageExportError>> {
        Box::pin(async {
            self.exported.store(true, Ordering::Relaxed);
            Ok(())
        })
    }
}

fn mount_vantage(state: &Arc<ServerState>) -> (Router, Arc<FakeVantageLogger>) {
    let logger = Arc::new(FakeVantageLogger::default());
    state.shared.vantage_loggers.register(
        Arc::<FakeVantageLogger>::clone(&logger),
        VantageCallbackList::Callbacks,
    );
    let routes = router(Arc::clone(state), Router::new(), Router::new());
    (routes, logger)
}

fn publish_settings(live: &mut ProxyConfigState) {
    let settings = live.litellm_settings.resolved();
    live.snapshot.insert(
        "litellm_settings".to_owned(),
        JsonValue::Object(settings.into_iter().collect()),
    );
}

fn assert_event_lists(loggers: &VantageLoggers, configured: bool) {
    let registered = |list| loggers.has_registered_in(list);
    assert_eq!(registered(VantageCallbackList::Success), configured);
    assert_eq!(registered(VantageCallbackList::Failure), configured);
    assert_eq!(registered(VantageCallbackList::AsyncSuccess), configured);
    assert_eq!(registered(VantageCallbackList::AsyncFailure), configured);
}

#[tokio::test]
async fn mount_fans_out_configured_vantage_loggers() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-admin}\nlitellm_settings: {callbacks: [vantage]}")
    .unwrap();
    let state = state_for(&config);
    let callbacks = JsonValue::from(config.sections.callback_settings.callbacks);
    let mut live = state.shared.config_sync.live_config.lock().await;
    live.litellm_settings
        .load_yaml(BTreeMap::from([("callbacks".to_owned(), callbacks)]));
    publish_settings(&mut live);
    drop(live);
    let _mounted = mount_vantage(&state);
    app::spend::start(&state).await;
    let loggers = &state.shared.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_eq!(loggers.remove_from_list(VantageCallbackList::Callbacks), 1);
    assert_event_lists(loggers, true);
    assert_eq!(loggers.snapshot().len(), 1);
}

#[tokio::test]
async fn mount_keeps_database_only_vantage_loggers_in_general_callbacks() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-admin}")
    .unwrap();
    let state = state_for(&config);
    let _mounted = mount_vantage(&state);
    app::spend::start(&state).await;
    let loggers = &state.shared.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert_event_lists(loggers, false);
}

async fn db_callback_state(fixture: &PostgresFixture, settings: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-admin, store_model_in_db: true}")
    .unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .build()
        .unwrap();
    let store = Arc::new(PostgresStore { pool: Some(pool) });
    let client = store.session().await.unwrap();
    client
        .execute(
            r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
               ('litellm_settings', to_jsonb($1::text)),
               ('vantage_settings', to_jsonb('{}'::text))"#,
            &[&settings],
        )
        .await
        .unwrap();
    drop(client);
    let state = state_over(&config, Some(RoutedStores::writer_only(store)));
    let mut live = state.shared.config_sync.live_config.lock().await;
    live.store_model_in_db = config.sections.model_patch.store_model_in_db;
    drop(live);
    reload_callbacks(&state).await;
    state
}

async fn reload_callbacks(state: &ServerState) {
    let config = &state.shared.config_sync.live_config;
    config
        .lock()
        .await
        .litellm_settings
        .apply_db_row(DbRow::LitellmSettings, BTreeMap::new());
    let fields = &state.shared.general_settings.state;
    let rows = &fields.database.as_ref().unwrap().rows;
    let row = rows.config_param("litellm_settings").await.unwrap();
    let mut live = config.lock().await;
    live.litellm_settings.apply_db_row(
        DbRow::LitellmSettings,
        object_entries(row.as_ref()).unwrap(),
    );
    publish_settings(&mut live);
}

#[rstest]
#[case::list(r#"{"callbacks":["vantage"]}"#, StatusCode::OK)]
#[case::single(r#"{"callbacks":"vantage"}"#, StatusCode::NOT_FOUND)]
#[case::unrelated(r#"{"callbacks":["lago"]}"#, StatusCode::NOT_FOUND)]
#[tokio::test]
async fn mount_db_callback_after_delete(#[case] settings: &str, #[case] expected: StatusCode) {
    let fixture = provision().await;
    let state = db_callback_state(&fixture, settings).await;
    let (routes, logger) = mount_vantage(&state);
    app::spend::start(&state).await;
    assert_after_delete(&state, routes, &logger, expected).await;
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn mount_during_callback_reload() {
    let fixture = provision().await;
    let state = db_callback_state(&fixture, r#"{"callbacks":["vantage"]}"#).await;
    let (routes, logger) = mount_vantage(&state);
    let mut reload = Box::pin(reload_callbacks(&state));
    assert!(reload.as_mut().now_or_never().is_none());
    let live = state.shared.config_sync.live_config.lock().await;
    assert!(live.litellm_settings.get("callbacks").is_none());
    drop(live);
    app::spend::start(&state).await;
    reload.await;
    assert_after_delete(&state, routes, &logger, StatusCode::OK).await;
    drop(state);
    fixture.close_async().await.unwrap();
}

async fn assert_after_delete(
    state: &ServerState,
    routes: Router,
    logger: &FakeVantageLogger,
    expected: StatusCode,
) {
    let loggers = &state.shared.vantage_loggers;
    let request = |method: &str, path: &str, body: &'static str| {
        Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer sk-admin")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let delete = request("DELETE", "/vantage/delete", "");
    assert_eq!(
        routes.clone().oneshot(delete).await.unwrap().status(),
        StatusCode::OK
    );
    assert!(!loggers.has_registered_in(VantageCallbackList::Callbacks));
    let export = request("POST", "/vantage/export", "{}");
    assert_eq!(routes.oneshot(export).await.unwrap().status(), expected);
    let configured = expected == StatusCode::OK;
    assert_event_lists(loggers, configured);
    assert_eq!(logger.exported.load(Ordering::Relaxed), configured);
}

const DEADLINE: Duration = Duration::from_secs(15);
const COMPLETION: &str = r#"{"id":"chatcmpl-finance","object":"chat.completion","created":1700000003,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const SEED: &str = "
users: [{user_id: owner}]
teams: [{team_id: blue}]
keys: [{token: sk-finance, user_id: owner, team_id: blue, role: internal_user}]
jwt_mappings:
  - {subject: owner, user_id: owner, jwt_claim_name: sub, jwt_issuer: local, is_active: false}
finops: {}
";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn provision() -> PostgresFixture {
    let source = Environment::parse_from(["billing"])
        .url
        .map(SecretString::from);
    let seed: FixtureSeed = serde_saphyr::from_str(SEED).unwrap();
    seed.validate().unwrap();
    PostgresFixture::provision_with_name_generator(source.as_ref(), &seed, &mut RandomDatabaseName)
        .resolve()
        .await
        .unwrap()
}

#[derive(Clone)]
struct Sink {
    sent: mpsc::Sender<Bytes>,
    release: CancellationToken,
}

async fn record(State(sink): State<Sink>, bytes: Bytes) -> StatusCode {
    sink.sent.try_send(bytes).unwrap();
    timeout(DEADLINE, sink.release.cancelled()).await.unwrap();
    StatusCode::ACCEPTED
}

struct Collector {
    base: String,
    release: CancellationToken,
    received: mpsc::Receiver<Bytes>,
    server: JoinSet<()>,
}

async fn listen() -> Collector {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (sent, received) = mpsc::channel(8);
    let release = CancellationToken::new();
    let fixture = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async { ([("content-type", "application/json")], COMPLETION) }),
        )
        .route("/api/v1/events", post(record))
        .with_state(Sink {
            sent,
            release: release.clone(),
        });
    let mut server = JoinSet::new();
    server.spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    Collector {
        base,
        release,
        received,
        server,
    }
}

fn variables(base: &str, charge: &str, trust: &str) -> BTreeMap<String, String> {
    [
        ("LAGO_API_BASE", base),
        ("LAGO_API_KEY", "local-lago"),
        ("LAGO_API_EVENT_CODE", "usage"),
        ("LAGO_API_CHARGE_BY", charge),
        ("OPENMETER_API_ENDPOINT", base),
        ("OPENMETER_API_KEY", "local-meter"),
        ("OPENMETER_EVENT_TYPE", "litellm_tokens"),
        ("OPENMETER_TRUST_REQUEST_USER", trust),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

struct Gateway {
    state: Arc<ServerState>,
    tasks: TaskTracker,
    routes: Router,
}

async fn boot(fixture: &PostgresFixture, base: &str, charge: &str, trust: &str) -> Gateway {
    let database = fixture.options.url.expose_secret();
    let text = format!(
        "general_settings:\n  master_key: sk-admin\n  database_url: {database}\n  disable_budget_reservation: true\nmodel_list:\n  - model_name: finops-chat\n    litellm_params: {{model: openai/gpt-4o, api_base: '{base}/v1', api_key: local}}\nlitellm_settings:\n  success_callback: [lago, openmeter]\n"
    );
    let environment = variables(base, charge, trust);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&text)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(11)).unwrap();
    let mut startup = StartupOutputs::in_memory(&executor.model_cost).unwrap();
    *startup.live_secrets.environment.lock().await = environment;
    let pool = Pool::builder(Manager::new(database.parse().unwrap(), NoTls))
        .max_size(4)
        .build()
        .unwrap();
    startup.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    let tasks = TaskTracker::new();
    let shared = shared_from_startup(&config, &executor, startup, &tasks, false)
        .await
        .unwrap();
    let (routes, state) = application(&config, executor, shared, &tasks)
        .await
        .unwrap();
    app::start(&state).await.unwrap();
    Gateway {
        state,
        tasks,
        routes,
    }
}

impl Gateway {
    async fn drain(self) {
        drop(self.routes);
        self.state.shared.shutdown.start_shutdown();
        self.tasks.close();
        self.tasks.wait().await;
        self.state.auth_key_lookup.tasks.close();
        self.state.auth_key_lookup.tasks.wait().await;
        self.state.shared.http.drain(DEADLINE).await.unwrap();
        let logging = logging_wiring::Slot::wiring(&self.state).unwrap();
        assert!(logging.pipeline.stop().await.drained);
    }
}

#[derive(Deserialize)]
struct Subscription {
    external_subscription_id: String,
    code: String,
    properties: Usage,
}
#[derive(Deserialize)]
struct Usage {
    total_tokens: i64,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Delivery {
    Lago { event: Subscription },
    OpenMeter { subject: String, data: Usage },
}

async fn request_chat(routes: Router) {
    let body =
        r#"{"model":"finops-chat","user":"shopper","messages":[{"role":"user","content":"hi"}]}"#;
    let request = Request::post("/v1/chat/completions")
        .header("authorization", "Bearer sk-finance")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("Hello"));
}

#[rstest]
#[case::end_user("end_user_id", "true", "shopper", "shopper")]
#[case::team("team_id", "false", "blue", "owner")]
#[case::key_user("user_id", "true", "owner", "shopper")]
#[tokio::test]
async fn callback_metering_subjects(
    #[case] charge: &str,
    #[case] trust: &str,
    #[case] subscription: &str,
    #[case] subject: &str,
) {
    let fixture = provision().await;
    let mut collector = listen().await;
    let gateway = Box::pin(boot(&fixture, &collector.base, charge, trust)).await;
    let catalog = &gateway.state.callback_loggers;
    let lago = catalog.existing("lago").unwrap();
    let meter = catalog.existing("openmeter").unwrap();
    // The collector withholds its replies until the client has its entire completion.
    timeout(Duration::from_secs(8), request_chat(gateway.routes.clone()))
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&lago, &catalog.existing("lago").unwrap()));
    assert!(Arc::ptr_eq(&meter, &catalog.existing("openmeter").unwrap()));
    collector.release.cancel();
    timeout(DEADLINE, gateway.drain()).await.unwrap();
    collector.server.shutdown().await;
    fixture.close_async().await.unwrap();
    check_deliveries(&mut collector.received, subscription, subject);
}

fn check_deliveries(messages: &mut mpsc::Receiver<Bytes>, subscription: &str, subject: &str) {
    let mut received_lago = false;
    let mut received_meter = false;
    while let Ok(bytes) = messages.try_recv() {
        match serde_json::from_slice::<Delivery>(&bytes).unwrap() {
            Delivery::Lago { event } => {
                assert_eq!(event.external_subscription_id, subscription);
                assert_eq!(event.code, "usage");
                assert_eq!(event.properties.total_tokens, 5);
                received_lago = true;
            }
            Delivery::OpenMeter {
                subject: actual,
                data,
            } => {
                assert_eq!(actual, subject);
                assert_eq!(data.total_tokens, 5);
                received_meter = true;
            }
        }
    }
    assert!(received_lago);
    assert!(received_meter);
}
