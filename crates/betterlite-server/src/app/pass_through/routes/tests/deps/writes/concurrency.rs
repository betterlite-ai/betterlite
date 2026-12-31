use std::future::pending;
use std::str::from_utf8;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_base::auth_context::testing::master_caller;
use deadpool_postgres::Transaction;
use futures_util::FutureExt as _;
use futures_util::future::{Either, join, select};
use rstest::rstest;
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use super::super::server_state;
use super::{
    CREATED, CREATED_PATH, FIELD, PATH, SECOND, SECOND_PATH, STORED_SQL, check_source,
    create_request, database, drained, fixture_writer, served_live, stored,
};
use crate::app::admin::config::mount_config;
use crate::app::pass_through::routes::deps::config;
use crate::app::pass_through::routes::deps::publication::{publish, record};
use crate::app::pass_through::routes::deps::writes::{Writer, routes};
use crate::audit_events::record::AuditLogRecord;
use crate::audit_events::sink::{AuditLogRepository, AuditRepositoryError};
use crate::config_fields::ports::ConfigFieldCaller;
use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
use crate::endpoints::passthrough_config_reads::ports::GeneralSettingsReader as _;
use crate::proxy_config_state::database::ConfigSectionTransaction as _;
use crate::proxy_config_state::database::postgres::decode_section_values;
use crate::routes::tests::{empty_config, state_over};
use crate::shared_ports::tests::support::{RecordingRepository, audit_sink, value};

const AUDIT_ROWS_SQL: &str = r#"SELECT "table_name" FROM "LiteLLM_AuditLog""#;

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

#[tokio::test]
async fn concurrent_creates_over_a_database_keep_both_endpoints_and_their_audits() {
    let (fixture, store) = database().await;
    let (replica, stale_reader) = database().await;
    let mut routed = RoutedStores::writer_only(Arc::clone(&store));
    routed.reader = stale_reader;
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

async fn create_while_locked(writer: &Arc<Writer>) -> Response {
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
    let response = routes(Arc::clone(writer))
        .oneshot(create_request(CREATED))
        .await
        .unwrap();
    resume.send(()).unwrap();
    busy.await.unwrap();
    response
}

#[tokio::test]
async fn a_failed_publish_answers_its_error_after_the_row_is_stored() {
    let (fixture, store, mut base) = fixture_writer().await;
    base.publish_wait = Duration::from_millis(100);
    let writer = Arc::new(base);
    let response = create_while_locked(&writer).await;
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
    timeout(Duration::from_secs(1), wait_for_locks(&blocker, 1))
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

async fn wait_for_locks(lock: &Transaction<'_>, count: usize) {
    let waiting = "SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database())";
    while lock.query(waiting, &[]).await.unwrap().len() < count {
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_field_update_and_create_keep_both_fields_and_the_live_route() {
    let (fixture, store, writer) = fixture_writer().await;
    let state = &writer.state;
    let app = mount_config(config::routes(state), state);
    let payload = r#"{"field_name":"max_parallel_requests","field_value":7,"config_type":"general_settings"}"#;
    let field = Request::post("/config/field/update")
        .extension(master_caller())
        .body(Body::from(payload))
        .unwrap();
    let mut client = store.session().await.unwrap();
    let lock = client.transaction().await.unwrap();
    lock.lock_section(Section::GeneralSettings).await.unwrap();
    let mut both = Box::pin(join(
        app.clone().oneshot(create_request(CREATED)),
        app.oneshot(field),
    ));
    let waiting = Box::pin(wait_for_locks(&lock, 2));
    let blocked = select(waiting, &mut both);
    assert!(matches!(
        timeout(Duration::from_secs(5), blocked).await.unwrap(),
        Either::Left(_)
    ));
    lock.commit().await.unwrap();
    drop(client);
    let (created, updated) = timeout(Duration::from_secs(30), both).await.unwrap();
    assert_eq!(created.unwrap().status(), StatusCode::OK);
    assert_eq!(updated.unwrap().status(), StatusCode::OK);
    let row = decode_section_values(Section::GeneralSettings, &stored(&store).await).unwrap();
    let limit = row.get("max_parallel_requests").unwrap();
    assert_eq!(limit, &JsonValue::from(7_i32));
    assert!(row.get(FIELD).unwrap().to_string().contains(CREATED_PATH));
    assert!(served_live(state, CREATED_PATH));
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}
