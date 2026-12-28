use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Path;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use axum::{Extension, Router};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use betterlite_server_spend::finops::vantage_exports::{self, EXPORT_PATH, ExportState};
use betterlite_server_spend::finops::vantage_routes::{self, DELETE_PATH, VantageRoutesState};
use futures_util::FutureExt as _;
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
const LIMIT: Duration = Duration::from_secs(10);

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
        let sql = r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
            ('litellm_settings', $1::text::jsonb),
            ('vantage_settings', jsonb_build_object('base_url', $2::text))"#;
        execute_sql(store, sql, &[&settings, &self.stored]).await;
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

    async fn export(&mut self, app: &Gateway, destination: &str) {
        app.request(FIRST, EXPORT_PATH, "{}", StatusCode::OK).await;
        assert_eq!(self.uploads.try_recv().unwrap(), destination);
        assert!(self.uploads.is_empty());
    }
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
