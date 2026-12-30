use std::collections::BTreeMap;
use std::future::pending;
use std::path::PathBuf;
use std::str::from_utf8;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_config::sections::settings::{FieldSource, JsonValue, Section};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::FutureExt as _;
use futures_util::future::join;
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{sleep, timeout};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::server_state;
use crate::app::pass_through::configured::matching::{RouteMatch, match_route};
use crate::app::pass_through::routes::deps::config;
use crate::app::pass_through::routes::deps::publication::{publish, record};
use crate::app::pass_through::routes::deps::writes::{Writer, routes};
use crate::audit_events::record::AuditLogRecord;
use crate::audit_events::sink::{AuditLogRepository, AuditRepositoryError};
use crate::config_fields::ports::ConfigFieldCaller;
use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
use crate::endpoints::passthrough_config_reads::ports::GeneralSettingsReader as _;
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldUpdate, GeneralSettingsStore as _,
};
use crate::proxy_config_state::database::ConfigSectionTransaction as _;
use crate::proxy_config_state::state::ProxyConfigState;
use crate::routes::tests::{empty_config, executor_and_shared, state_over};
use crate::shared_ports::tests::support::{RecordingRepository, audit_sink, value};
use crate::state::ServerState;

const FIELD: &str = "pass_through_endpoints";
const CREATED_PATH: &str = "/writes-created";
const CREATED: &str =
    r#"{"id":"first","path": "/writes-created", "target": "http://127.0.0.1:9/created"}"#;
const SECOND_PATH: &str = "/writes-second";
const SECOND: &str = r#"{"path": "/writes-second", "target": "http://127.0.0.1:9/second"}"#;
const PATH: &str = "/config/pass_through_endpoint";
const READER: &str = r#"{"user_id": "reader", "user_role": "internal_user", "allowed_routes": ["/config/pass_through_endpoint"]}"#;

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

fn create_request(body: &'static str) -> Request<Body> {
    let request = Request::post(PATH).extension(master_caller());
    request.body(Body::from(body)).unwrap()
}

fn served_live(state: &ServerState, path: &str) -> bool {
    let routes = state.shared.config_sync.pass_through.routes.lock().unwrap();
    matches!(match_route(&routes, path, "POST"), RouteMatch::Found { .. })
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

async fn stored(store: &PostgresStore) -> String {
    let client = store.session().await.unwrap();
    client.query_one(STORED_SQL, &[]).await.unwrap().get(0)
}

async fn drained(writer: &Writer) {
    writer.tasks.close();
    timeout(Duration::from_secs(5), writer.tasks.wait())
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_creates_over_a_database_keep_both_endpoints_and_their_audits() {
    let (fixture, store) = database().await;
    let (replica, stale) = database().await;
    let mut routed = RoutedStores::writer_only(Arc::clone(&store));
    routed.reader = stale;
    let state = state_over(&empty_config(), Some(routed));
    let app = config::routes(&state);
    let both = join(
        app.clone().oneshot(create_request(CREATED)),
        app.clone().oneshot(create_request(SECOND)),
    );
    let (first, second) = timeout(Duration::from_secs(30), both).await.unwrap();
    assert_eq!(first.unwrap().status(), StatusCode::OK);
    assert_eq!(second.unwrap().status(), StatusCode::OK);
    assert!(served_live(&state, CREATED_PATH));
    assert!(served_live(&state, SECOND_PATH));
    let row = stored(&store).await;
    assert!(row.contains(CREATED_PATH));
    assert!(row.contains(SECOND_PATH));
    let read = Request::get(PATH)
        .extension(master_caller())
        .body(Body::empty())
        .unwrap();
    let answer = app.oneshot(read).await.unwrap();
    let body = to_bytes(answer.into_body(), 10_000).await.unwrap();
    let text = from_utf8(&body).unwrap();
    assert!(text.contains(CREATED_PATH) && text.contains(SECOND_PATH));
    drained(&Writer::new(state)).await;
    let client = store.session().await.unwrap();
    let audits = client.query(AUDIT_ROWS_SQL, &[]).await.unwrap();
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[0].get::<_, String>(0), "LiteLLM_Config");
    drop(client);
    drop(store);
    fixture.close_async().await.unwrap();
    replica.close_async().await.unwrap();
}

async fn fixture_writer() -> (PostgresFixture, Arc<PostgresStore>, Writer) {
    let (fixture, store) = database().await;
    let routed = RoutedStores::writer_only(Arc::clone(&store));
    let state = state_over(&empty_config(), Some(routed));
    (fixture, store, Writer::new(state))
}

async fn check_source(state: &ServerState) {
    let config = state.shared.general_settings.state.config.lock().await;
    assert_eq!(
        config.general_settings.resolution(FIELD).source(),
        FieldSource::Db
    );
    assert!(
        config
            .general_settings
            .db_value(FIELD)
            .unwrap()
            .to_string()
            .contains(CREATED_PATH)
    );
}

#[tokio::test]
async fn an_admin_create_stores_publishes_and_serves_the_endpoint() {
    let (fixture, store, base) = fixture_writer().await;
    let writer = Arc::new(base);
    let state = &writer.state;
    let app = routes(Arc::clone(&writer));
    let response = app.oneshot(create_request(CREATED)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    check_source(state).await;
    let parallel = ConfigFieldUpdate {
        field_name: "max_parallel_requests".to_owned(),
        field_value: serde_json::from_str("7").unwrap(),
    };
    state
        .shared
        .general_settings
        .update_field(parallel)
        .await
        .unwrap();
    check_source(state).await;
    let row = stored(&store).await;
    assert!(row.contains(CREATED_PATH) && row.contains("max_parallel_requests"));
    let visible = writer
        .general_setting(FIELD, CallerAccess::FullAdmin)
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&visible)
            .unwrap()
            .contains(CREATED_PATH)
    );
    let viewed = writer
        .general_setting(FIELD, CallerAccess::AdminView)
        .await
        .unwrap();
    assert!(
        !serde_json::to_string(&viewed)
            .unwrap()
            .contains(CREATED_PATH)
    );
    assert!(
        writer
            .general_setting(FIELD, CallerAccess::Limited)
            .await
            .is_err()
    );
    assert!(served_live(state, CREATED_PATH));
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

const FILE_PATH: &str = "/writes-file";
const FILE_CONFIG: &str = r#"{"general_settings": {"pass_through_endpoints": [{"path": "/writes-file", "target": "http://127.0.0.1:9/file"}]}}"#;
const CACHED_KEY: &str = "litellm_config:param:general_settings";

#[tokio::test]
async fn a_write_keeps_the_other_stored_settings_drops_the_cached_row_and_lists_the_file_entries() {
    let (fixture, store) = database().await;
    let config = empty_config();
    let routed = RoutedStores::writer_only(Arc::clone(&store));
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), Some(routed));
    let mut file = ProxyConfigState::new(PathBuf::from("config.yaml"), false);
    file.replace_snapshot(&serde_json::from_str(FILE_CONFIG).unwrap());
    shared.proxy_config = Arc::new(file);
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let parallel = ConfigFieldUpdate {
        field_name: "max_parallel_requests".to_owned(),
        field_value: serde_json::from_str("7").unwrap(),
    };
    let settings = &state.shared.general_settings;
    settings.update_field(parallel).await.unwrap();
    let cache = &state.shared.config_sync.config_cache;
    let options = CacheOptions {
        ttl: None,
        local_only: true,
        refresh_ttl: false,
    };
    cache
        .async_set_cache(CACHED_KEY, &Json::Bool(true), options)
        .await;
    let writer = Arc::new(Writer::new(Arc::clone(&state)));
    let response = routes(Arc::clone(&writer))
        .oneshot(create_request(CREATED))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(cache.async_get_cache(CACHED_KEY, true).await.is_none());
    let live = settings.state.config.lock().await;
    let kept = live.general_settings.resolution("max_parallel_requests");
    assert_eq!(kept.source(), FieldSource::Db);
    let listed = live
        .general_settings
        .get(FIELD)
        .unwrap()
        .as_array()
        .unwrap();
    let paths: Vec<_> = listed.iter().map(|entry| entry.get("path")).collect();
    let created = JsonValue::from(CREATED_PATH);
    let declared = JsonValue::from(FILE_PATH);
    assert_eq!(paths, [Some(&created), Some(&declared)]);
    drop(live);
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_deleted_route_cannot_be_reinstalled_by_a_late_publication() {
    let (fixture, store, base) = fixture_writer().await;
    let writer = Arc::new(base);
    let app = routes(Arc::clone(&writer));
    let response = app.clone().oneshot(create_request(CREATED)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let old = writer.read().await.unwrap();
    let delete = Request::delete(format!("{PATH}?endpoint_id=first"))
        .extension(master_caller())
        .body(Body::empty())
        .unwrap();
    let reply = app.oneshot(delete).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    publish(&writer, &old).await.unwrap();
    assert!(!served_live(&writer.state, CREATED_PATH));
    assert!(!stored(&store).await.contains(CREATED_PATH));
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_granted_non_admin_key_changes_no_endpoint() {
    let (fixture, store, base) = fixture_writer().await;
    let writer = Arc::new(base);
    let mut request = create_request(CREATED);
    request
        .extensions_mut()
        .insert(caller_through_key_stage(READER));
    let response = routes(Arc::clone(&writer)).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!served_live(&writer.state, CREATED_PATH));
    let client = store.session().await.unwrap();
    assert!(client.query(STORED_SQL, &[]).await.unwrap().is_empty());
    drop(client);
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_write_without_a_caller_answers_unauthorized() {
    let mut request = create_request(CREATED);
    request.extensions_mut().clear();
    let app = config::routes(&server_state());
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_cancelled_write_still_stores_and_publishes_the_list() {
    let (fixture, store, base) = fixture_writer().await;
    let writer = Arc::new(base);
    let sent = routes(Arc::clone(&writer)).oneshot(create_request(CREATED));
    assert!(sent.now_or_never().is_none());
    drained(&writer).await;
    assert!(stored(&store).await.contains(CREATED_PATH));
    assert!(served_live(&writer.state, CREATED_PATH));
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_failed_publish_answers_its_error_after_the_row_is_stored() {
    let (fixture, store, mut base) = fixture_writer().await;
    base.publish_wait = Duration::from_millis(100);
    let writer = Arc::new(base);
    let live = Arc::clone(&writer.state.shared.config_sync.live_config);
    let (ready, waiting) = oneshot::channel();
    let (resume, paused) = sync_channel(1);
    let busy = writer.tasks.spawn_blocking(move || {
        let guard = live.blocking_lock();
        ready.send(()).unwrap();
        paused.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(guard);
    });
    waiting.await.unwrap();
    let response = routes(Arc::clone(&writer))
        .oneshot(create_request(CREATED))
        .await
        .unwrap();
    resume.send(()).unwrap();
    busy.await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(stored(&store).await.contains(CREATED_PATH));
    assert!(!served_live(&writer.state, CREATED_PATH));
    let list = writer
        .general_setting(FIELD, CallerAccess::FullAdmin)
        .await
        .unwrap();
    assert!(list.is_some());
    assert!(served_live(&writer.state, CREATED_PATH));
    check_source(&writer.state).await;
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn stalled_storage_does_not_block_live_config_or_shutdown() {
    let (fixture, store, mut base) = fixture_writer().await;
    base.database_wait = Duration::from_secs(2);
    let writer = Arc::new(base);
    let mut client = store.session().await.unwrap();
    let blocker = client.transaction().await.unwrap();
    blocker
        .lock_section(Section::GeneralSettings)
        .await
        .unwrap();
    let sent = routes(Arc::clone(&writer)).oneshot(create_request(CREATED));
    assert!(sent.now_or_never().is_none());
    let waiting = "SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database())";
    timeout(Duration::from_secs(1), async {
        while blocker.query(waiting, &[]).await.unwrap().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let live = &writer.state.shared.config_sync.live_config;
    drop(live.try_lock().unwrap());
    drained(&writer).await;
    blocker.rollback().await.unwrap();
    assert!(client.query(STORED_SQL, &[]).await.unwrap().is_empty());
    drop(client);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_write_that_never_gets_the_turn_answers_internal_error() {
    let mut writer = Writer::new(server_state());
    writer.slots = Arc::new(Semaphore::new(0));
    let reply = routes(Arc::new(writer))
        .oneshot(create_request(CREATED))
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[rstest]
#[case::offline(false, 0)]
#[case::stalled(true, 1)]
#[tokio::test(start_paused = true)]
async fn an_audit_insert_waits_for_a_slot_and_gives_it_back_at_its_deadline(
    #[case] online: bool,
    #[case] expected: usize,
) {
    let audits = Arc::new(Audits {
        online,
        inserts: Semaphore::new(0),
    });
    let mut sink = audit_sink(&Arc::new(RecordingRepository::default()));
    sink.repository = Arc::<Audits>::clone(&audits);
    let mut writer = Writer::new(server_state());
    writer.audit = Arc::new(sink);
    writer.audits = Arc::new(Semaphore::new(1));
    let caller = ConfigFieldCaller::from_principal(&master_caller().principal).unwrap();
    record(&writer, &caller, value("{}"), value("{}"));
    record(&writer, &caller, value("{}"), value("{}"));
    sleep(Duration::from_secs(11)).await;
    assert_eq!(audits.inserts.available_permits(), expected);
    record(&writer, &caller, value("{}"), value("{}"));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        audits.inserts.available_permits(),
        expected.saturating_mul(2)
    );
}
