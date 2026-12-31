mod concurrency;
mod reload;

use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::sections::settings::FieldSource;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::SecretString;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::server_state;
use crate::app::pass_through::configured::matching::{RouteMatch, match_route};
use crate::app::pass_through::mount;
use crate::app::pass_through::routes::deps::config;
use crate::app::pass_through::routes::deps::writes::{Writer, routes};
use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
use crate::endpoints::passthrough_config_reads::ports::GeneralSettingsReader as _;
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldUpdate, GeneralSettingsStore as _,
};
use crate::routes::tests::{empty_config, state_over};
use crate::state::ServerState;

const FIELD: &str = "pass_through_endpoints";
const CREATED_PATH: &str = "/writes-created";
const CREATED: &str =
    r#"{"id":"first","path": "/writes-created", "target": "http://127.0.0.1:9/created"}"#;
const SECOND_PATH: &str = "/writes-second";
const SECOND: &str = r#"{"path": "/writes-second", "target": "http://127.0.0.1:9/second"}"#;
const PATH: &str = "/config/pass_through_endpoint";
const READER: &str = r#"{"user_id": "reader", "user_role": "internal_user", "allowed_routes": ["/config/pass_through_endpoint"]}"#;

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
        .max_size(4)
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

async fn fixture_writer() -> (PostgresFixture, Arc<PostgresStore>, Writer) {
    let (fixture, store) = database().await;
    let routed = RoutedStores::writer_only(Arc::clone(&store));
    let state = state_over(&empty_config(), Some(routed));
    (fixture, store, Writer::new(state))
}

async fn set_parallel_limit(state: &ServerState) {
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
    set_parallel_limit(state).await;
    check_source(state).await;
    let row = stored(&store).await;
    assert!(row.contains(CREATED_PATH) && row.contains("max_parallel_requests"));
    check_access(&writer).await;
    assert!(served_live(state, CREATED_PATH));
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

async fn check_access(writer: &Writer) {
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

fn edit_request(method: &str, suffix: &str, body: &'static str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(format!("{PATH}{suffix}"))
        .extension(master_caller())
        .body(Body::from(body))
        .unwrap()
}

async fn get_relay(app: &Router, status: StatusCode) {
    let request = Request::get("/relay").body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
    assert!(!response.headers().contains_key(header::ALLOW));
    let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
    assert!(from_utf8(&bytes).unwrap().contains("/relay"));
}

#[tokio::test]
async fn narrowing_and_deleting_a_mounted_route_keep_its_installed_methods() {
    let (fixture, _store, writer) = fixture_writer().await;
    let app = mount(Router::new(), &writer.state);
    let initial =
        r#"{"id":"relay","path":"/relay","target":"http://127.0.0.1:9","methods":["GET","POST"]}"#;
    let narrowed = r#"{"path":"/relay","target":"http://127.0.0.1:9","methods":["POST"]}"#;
    let created = app.clone().oneshot(create_request(initial)).await.unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let update = edit_request("POST", "/relay", narrowed);
    assert_eq!(
        app.clone().oneshot(update).await.unwrap().status(),
        StatusCode::OK
    );
    get_relay(&app, StatusCode::METHOD_NOT_ALLOWED).await;
    assert!(served_live(&writer.state, "/relay"));
    let delete = edit_request("DELETE", "?endpoint_id=relay", "");
    assert_eq!(
        app.clone().oneshot(delete).await.unwrap().status(),
        StatusCode::OK
    );
    get_relay(&app, StatusCode::NOT_FOUND).await;
    assert!(!served_live(&writer.state, "/relay"));
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::update("POST", "/first", CREATED, StatusCode::NOT_FOUND)]
#[case::delete("DELETE", "?endpoint_id=first", "", StatusCode::BAD_REQUEST)]
#[case::bad_body("POST", "/first", "{}", StatusCode::UNPROCESSABLE_ENTITY)]
#[case::missing_id("DELETE", "", "", StatusCode::UNPROCESSABLE_ENTITY)]
#[case::create("POST", "", CREATED, StatusCode::SERVICE_UNAVAILABLE)]
#[tokio::test]
async fn a_disconnected_database_still_validates_before_the_failed_read(
    #[case] method: &str,
    #[case] suffix: &str,
    #[case] body: &'static str,
    #[case] expected: StatusCode,
) {
    let mut writer = Writer::new(server_state());
    writer.database = Some(Arc::new(PostgresStore { pool: None }));
    let request = edit_request(method, suffix, body);
    let response = routes(Arc::new(writer)).oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
}
