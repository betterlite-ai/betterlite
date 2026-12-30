use std::future::pending;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::{FieldSource, JsonValue};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::FutureExt as _;
use futures_util::future::join;
use secrecy::SecretString;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::{sleep, timeout};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::server_state;
use crate::app::pass_through::configured::matching::{RouteMatch, match_route};
use crate::app::pass_through::routes::deps::writes::{
    AUDIT_SLOTS, CallerSettings, Deferred, WriteBase, Writer, routes,
};
use crate::audit_events::record::AuditLogRecord;
use crate::audit_events::sink::{AuditLogRepository, AuditRepositoryError};
use crate::config_fields::ConfigFieldState;
use crate::config_fields::ports::ConfigFieldCaller;
use crate::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldUpdate, GeneralSettingsStore as _,
};
use crate::proxy_config_state::snapshot::ConfigWithBaseline;
use crate::proxy_config_state::state::ProxyConfigState;
use crate::routes::tests::{empty_config, state_over};
use crate::shared_ports::settings::ProxySettingsStore;
use crate::shared_ports::tests::support::{
    Overlay, SettingsFakes, config_field_state, settings_fakes, value,
};
use crate::state::ServerState;

const FIELD: &str = "pass_through_endpoints";
const CREATED_PATH: &str = "/writes-created";
const CREATED: &str = r#"{"path": "/writes-created", "target": "http://127.0.0.1:9/created"}"#;
const SECOND_PATH: &str = "/writes-second";
const SECOND: &str = r#"{"path": "/writes-second", "target": "http://127.0.0.1:9/second"}"#;
const PATH: &str = "/config/pass_through_endpoint";
const READER: &str = r#"{"user_id": "reader", "user_role": "internal_user", "allowed_routes": ["/config/pass_through_endpoint"]}"#;

// publish_pass_through's shape: the overlay worker locks the live config the write just edited
struct LiveOverlay {
    config: Arc<Mutex<ProxyConfigState>>,
    served: StdMutex<Vec<Vec<JsonValue>>>,
}

#[async_trait]
impl ConfigOverlayPort for LiveOverlay {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        Err(ConfigOverlayPortError::Reload)
    }

    async fn serve_pass_through_endpoints(
        &self,
        db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        drop(self.config.lock().await);
        self.served.lock().unwrap().push(db_endpoints.to_vec());
        Ok(())
    }
}

struct Written {
    status: StatusCode,
    fakes: SettingsFakes,
    overlay: Arc<LiveOverlay>,
    state: Arc<ServerState>,
}

// an audit store that is offline, or one whose insert never ends
struct Audits {
    online: bool,
    inserts: Semaphore,
}

#[async_trait]
impl AuditLogRepository for Audits {
    fn available(&self) -> bool {
        self.online
    }

    async fn insert_audit_log(&self, _record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.inserts.add_permits(1);
        pending().await
    }
}

fn settings(fakes: &SettingsFakes) -> (Arc<ProxySettingsStore>, Arc<LiveOverlay>) {
    store_over(config_field_state(fakes, "{}"))
}

fn store_over(state: ConfigFieldState) -> (Arc<ProxySettingsStore>, Arc<LiveOverlay>) {
    let overlay = Arc::new(LiveOverlay {
        config: Arc::clone(&state.config),
        served: StdMutex::new(Vec::new()),
    });
    let store = ProxySettingsStore {
        state,
        overlay: Arc::<LiveOverlay>::clone(&overlay),
    };
    (Arc::new(store), overlay)
}

fn writer_over(settings: Arc<ProxySettingsStore>, tasks: TaskTracker, slots: usize) -> Arc<Writer> {
    Arc::new(Writer {
        settings,
        order: Arc::new(Mutex::new(())),
        tasks,
        audits: Arc::new(Semaphore::new(slots)),
    })
}

// the route takes the write turn before the read; a direct caller takes it the same way
async fn caller_store(writer: &Arc<Writer>, context: &AuthContext) -> CallerSettings {
    let turn = Arc::clone(&writer.order).lock_owned().await;
    CallerSettings {
        writer: Arc::clone(writer),
        caller: ConfigFieldCaller::from_principal(&context.principal).unwrap(),
        turn: Mutex::new(Some(turn)),
    }
}

fn write_base(writer: &Arc<Writer>, state: &ServerState) -> WriteBase {
    let shared = &state.shared;
    WriteBase {
        writer: Arc::clone(writer),
        routes: Arc::clone(&shared.config_sync.pass_through.routes),
        secrets: Arc::clone(&shared.secrets),
        environment: Arc::new(shared.environment.clone()),
    }
}

fn create_request(body: &'static str) -> Request<Body> {
    let request = Request::post(PATH).extension(master_caller());
    request.body(Body::from(body)).unwrap()
}

async fn create_as(caller: Option<AuthContext>) -> Written {
    let state = server_state();
    let fakes = settings_fakes(true, Overlay::working());
    let (store, overlay) = settings(&fakes);
    let writer = writer_over(store, TaskTracker::new(), AUDIT_SLOTS);
    let app = routes(write_base(&writer, &state));
    let mut request = Request::post(PATH);
    if let Some(context) = caller {
        request = request.extension(context);
    }
    let sent = app.oneshot(request.body(Body::from(CREATED)).unwrap());
    let response = timeout(Duration::from_secs(5), sent)
        .await
        .unwrap()
        .unwrap();
    Written {
        status: response.status(),
        fakes,
        overlay,
        state,
    }
}

fn served_live(state: &ServerState, path: &str) -> bool {
    let routes = state.shared.config_sync.pass_through.routes.lock().unwrap();
    matches!(match_route(&routes, path, "POST"), RouteMatch::Found { .. })
}

#[tokio::test]
async fn an_admin_create_stores_publishes_and_serves_the_endpoint() {
    let written = create_as(Some(master_caller())).await;
    assert_eq!(written.status, StatusCode::OK);
    let inserted = written.fakes.store.inserted_rows();
    assert_eq!(inserted.len(), 1);
    assert!(inserted[0].1.to_string().contains(CREATED_PATH));
    let served = written.overlay.served.lock().unwrap().clone();
    assert_eq!(served.len(), 1);
    assert!(served[0][0].to_string().contains(CREATED_PATH));
    assert!(served_live(&written.state, CREATED_PATH));
}

#[tokio::test]
async fn a_granted_non_admin_key_changes_no_endpoint() {
    let written = create_as(Some(caller_through_key_stage(READER))).await;
    assert_eq!(written.status, StatusCode::BAD_REQUEST);
    assert!(written.fakes.store.inserted_rows().is_empty());
    assert!(written.overlay.served.lock().unwrap().is_empty());
    assert!(!served_live(&written.state, CREATED_PATH));
}

#[tokio::test]
async fn a_write_without_a_caller_answers_unauthorized() {
    let written = create_as(None).await;
    assert_eq!(written.status, StatusCode::UNAUTHORIZED);
    assert!(written.fakes.store.inserted_rows().is_empty());
}

#[tokio::test]
async fn the_caller_store_reads_the_stored_list_with_the_callers_role() {
    let fakes = settings_fakes(true, Overlay::working());
    let row = format!(r#"{{"pass_through_endpoints": [{CREATED}]}}"#);
    fakes.rows.set("general_settings", value(&row));
    let (store, _overlay) = settings(&fakes);
    let writer = writer_over(store, TaskTracker::new(), AUDIT_SLOTS);
    let info = caller_store(&writer, &master_caller())
        .await
        .get_field(FIELD)
        .await
        .unwrap();
    assert_eq!(info.field_name, FIELD);
    let JsonData::Array(items) = info.field_value else {
        panic!("a stored list");
    };
    assert_eq!(items.len(), 1);
    let refused = caller_store(&writer, &caller_through_key_stage(READER))
        .await
        .get_field(FIELD)
        .await
        .unwrap_err();
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
}

// the request goes away after its first poll; the tracked write still stores and publishes the list
#[tokio::test]
async fn a_cancelled_write_still_stores_and_publishes_the_list() {
    let fakes = settings_fakes(true, Overlay::working());
    let (store, overlay) = settings(&fakes);
    let writer = writer_over(store, TaskTracker::new(), AUDIT_SLOTS);
    let caller = caller_store(&writer, &master_caller()).await;
    drop(caller.update_field(created()).now_or_never());
    writer.tasks.close();
    timeout(Duration::from_secs(5), writer.tasks.wait())
        .await
        .unwrap();
    assert_eq!(fakes.store.inserted_rows().len(), 1);
    assert_eq!(overlay.served.lock().unwrap().len(), 1);
    assert_eq!(fakes.repository.inserted().len(), 1);
}

fn created() -> ConfigFieldUpdate {
    ConfigFieldUpdate {
        field_name: FIELD.to_owned(),
        field_value: serde_json::from_str(&format!("[{CREATED}]")).unwrap(),
    }
}

fn audited_by(
    fakes: &SettingsFakes,
    online: bool,
    slots: usize,
) -> (Arc<Writer>, Arc<LiveOverlay>, Arc<Audits>) {
    let audits = Arc::new(Audits {
        online,
        inserts: Semaphore::new(0),
    });
    let mut state = config_field_state(fakes, "{}");
    Arc::get_mut(&mut state.audit).unwrap().repository = Arc::<Audits>::clone(&audits);
    let (store, overlay) = store_over(state);
    (
        writer_over(store, TaskTracker::new(), slots),
        overlay,
        audits,
    )
}

// LiteLLM starts the audit row with asyncio.create_task, so an insert that never ends holds neither this write nor the next
#[tokio::test]
async fn a_stalled_audit_insert_holds_no_write() {
    let fakes = settings_fakes(true, Overlay::working());
    let (writer, overlay, audits) = audited_by(&fakes, true, AUDIT_SLOTS);
    let first = caller_store(&writer, &master_caller()).await;
    let written = timeout(Duration::from_secs(5), first.update_field(created()));
    written.await.unwrap().unwrap();
    let reused = first.update_field(created()).await.unwrap_err();
    assert_eq!(reused.status, StatusCode::INTERNAL_SERVER_ERROR);
    let second = caller_store(&writer, &master_caller()).await;
    let again = timeout(Duration::from_secs(5), second.update_field(created()));
    again.await.unwrap().unwrap();
    assert_eq!(fakes.store.inserted_rows().len(), 2);
    assert_eq!(overlay.served.lock().unwrap().len(), 2);
    let both = timeout(Duration::from_secs(5), audits.inserts.acquire_many(2));
    drop(both.await.unwrap().unwrap());
}

#[tokio::test]
async fn an_offline_audit_store_is_never_asked() {
    let fakes = settings_fakes(true, Overlay::working());
    let (writer, overlay, audits) = audited_by(&fakes, false, AUDIT_SLOTS);
    let caller = caller_store(&writer, &master_caller()).await;
    caller.update_field(created()).await.unwrap();
    writer.tasks.close();
    timeout(Duration::from_secs(5), writer.tasks.wait())
        .await
        .unwrap();
    assert_eq!(overlay.served.lock().unwrap().len(), 1);
    assert_eq!(audits.inserts.available_permits(), 0);
}

// the row is stored before the publish fails; the error answers and the turn is free again
#[tokio::test]
async fn a_failed_publish_answers_its_error_after_the_row_is_stored() {
    let fakes = settings_fakes(true, Overlay::reloading());
    let store = ProxySettingsStore {
        state: config_field_state(&fakes, "{}"),
        overlay: Arc::<Overlay>::clone(&fakes.overlay),
    };
    let writer = writer_over(Arc::new(store), TaskTracker::new(), AUDIT_SLOTS);
    let caller = caller_store(&writer, &master_caller()).await;
    let failed = caller.update_field(created()).await.unwrap_err();
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fakes.store.inserted_rows().len(), 1);
    assert_eq!(fakes.overlay.served_lists().len(), 1);
    let next = timeout(
        Duration::from_secs(5),
        caller_store(&writer, &master_caller()),
    );
    drop(next.await.unwrap());
}

// one slot: the second row finds it taken and is dropped; past the insert deadline the slot frees for the third
#[tokio::test(start_paused = true)]
async fn an_audit_insert_waits_for_a_slot_and_gives_it_back_at_its_deadline() {
    let fakes = settings_fakes(true, Overlay::working());
    let (writer, overlay, audits) = audited_by(&fakes, true, 1);
    let first = caller_store(&writer, &master_caller()).await;
    first.update_field(created()).await.unwrap();
    let second = caller_store(&writer, &master_caller()).await;
    second.update_field(created()).await.unwrap();
    sleep(Duration::from_secs(11)).await;
    assert_eq!(audits.inserts.available_permits(), 1);
    let third = caller_store(&writer, &master_caller()).await;
    third.update_field(created()).await.unwrap();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(audits.inserts.available_permits(), 2);
    assert_eq!(fakes.store.inserted_rows().len(), 3);
    assert_eq!(overlay.served.lock().unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_write_that_never_gets_the_turn_answers_internal_error() {
    let state = server_state();
    let fakes = settings_fakes(true, Overlay::working());
    let (store, overlay) = settings(&fakes);
    let writer = writer_over(store, TaskTracker::new(), AUDIT_SLOTS);
    let held = Arc::clone(&writer.order).lock_owned().await;
    let app = routes(write_base(&writer, &state));
    let response = app.oneshot(create_request(CREATED)).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(fakes.store.inserted_rows().is_empty());
    assert!(overlay.served.lock().unwrap().is_empty());
    drop(held);
}

// the write defers only the publish; a reload still asks the server's own overlay
#[tokio::test]
async fn the_deferred_overlay_reloads_through_the_servers_overlay() {
    let fakes = settings_fakes(true, Overlay::working());
    let (store, overlay) = settings(&fakes);
    let writer = writer_over(store, TaskTracker::new(), AUDIT_SLOTS);
    let deferred = Deferred {
        inner: Arc::clone(&writer.settings.state.audit.repository),
        overlay,
        writer,
        endpoints: Mutex::new(None),
    };
    let reloaded = deferred.reload_config().await;
    assert!(matches!(reloaded, Err(ConfigOverlayPortError::Reload)));
}

const STORED_SQL: &str =
    r#"SELECT param_value::text FROM "LiteLLM_Config" WHERE param_name = 'general_settings'"#;
const AUDIT_ROWS_SQL: &str = r#"SELECT "table_name" FROM "LiteLLM_AuditLog""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Arc<PostgresStore>) {
    let url = Environment::parse_from(["pass-through-writes-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .build()
        .unwrap();
    (fixture, Arc::new(PostgresStore { pool: Some(pool) }))
}

// two creates at once through the server's live config and a real database: neither loses the other's endpoint
#[tokio::test]
async fn concurrent_creates_over_a_database_keep_both_endpoints_and_their_audits() {
    let (fixture, store) = database().await;
    let routed = RoutedStores::writer_only(Arc::clone(&store));
    let state = state_over(&empty_config(), Some(routed));
    let live = &state.shared.general_settings.state;
    let (settings, overlay) = store_over(ConfigFieldState {
        config: Arc::clone(&live.config),
        database: live.database.clone(),
        runtime: Arc::clone(&live.runtime),
        plugins: Arc::clone(&live.plugins),
        audit: Arc::clone(&live.audit),
    });
    let tasks = TaskTracker::new();
    let writer = writer_over(settings, tasks.clone(), AUDIT_SLOTS);
    let app = routes(write_base(&writer, &state));
    let both = join(
        app.clone().oneshot(create_request(CREATED)),
        app.oneshot(create_request(SECOND)),
    );
    let (first, second) = timeout(Duration::from_secs(30), both).await.unwrap();
    assert_eq!(first.unwrap().status(), StatusCode::OK);
    assert_eq!(second.unwrap().status(), StatusCode::OK);
    let unrelated = caller_store(&writer, &master_caller()).await;
    let parallel = ConfigFieldUpdate {
        field_name: "max_parallel_requests".to_owned(),
        field_value: serde_json::from_str("7").unwrap(),
    };
    unrelated.update_field(parallel).await.unwrap();
    tasks.close();
    timeout(Duration::from_secs(30), tasks.wait())
        .await
        .unwrap();
    let config = live.config.lock().await;
    let endpoints = config.general_settings.get(FIELD).unwrap().to_string();
    let source = config.general_settings.resolution(FIELD).source();
    drop(config);
    assert!(endpoints.contains(CREATED_PATH));
    assert!(endpoints.contains(SECOND_PATH));
    assert_eq!(source, FieldSource::Db);
    let served = overlay.served.lock().unwrap().clone();
    assert_eq!(served.len(), 2);
    assert_eq!(served[1].len(), 2);
    let client = store.session().await.unwrap();
    let stored = client.query(STORED_SQL, &[]).await.unwrap();
    assert_eq!(stored.len(), 1);
    let row = stored[0].get::<_, String>(0);
    assert!(row.contains(CREATED_PATH));
    assert!(row.contains(SECOND_PATH));
    assert!(row.contains("max_parallel_requests"));
    let audits = client.query(AUDIT_ROWS_SQL, &[]).await.unwrap();
    assert_eq!(audits.len(), 3);
    assert_eq!(audits[0].get::<_, String>(0), "LiteLLM_Config");
    drop(client);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}
