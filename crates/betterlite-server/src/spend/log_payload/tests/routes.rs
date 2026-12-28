use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::team_repository::repository::TeamQueryError;
use deadpool_postgres::{Manager, Pool, PoolError};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio_postgres::NoTls;

use super::support::{Answer, FakeKind, Fixture, admin, internal, json, seen, stored_row, viewer};
use crate::management_admins::ports::TeamReadError;
use crate::spend::log_payload::error::database_outage;
use crate::spend::visibility::error::VisibilityError;
use crate::state::auth_key_lookup::tests::database;

const OWN_PAYLOAD: &str = r#"{"messages":"own","metadata":{"user_api_key_user_id":"alice"}}"#;
const INTERNAL_ERROR: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
const UNAVAILABLE: &str = r#"{"error":{"message":"Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.","type":"no_db_connection","param":"None","code":"503"}}"#;
const FOREIGN_PAYLOAD: &str =
    r#"{"messages":"foreign","metadata":{"user_api_key_user_id":"mallory"}}"#;
const NO_DATABASE: &str = "Cannot authorize spend log access without a database connection. Connect a database or use a proxy admin key.";

#[tokio::test]
async fn refuses_a_request_without_an_identity() {
    let reply = Fixture::new(Some(Vec::new()))
        .call("/spend/logs/ui/req-1", None)
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_non_admin_without_a_database_is_refused_before_any_callback() {
    let mut fixture = Fixture::new(None);
    fixture.logger(
        FakeKind::Payload,
        "first",
        Answer::Found(OWN_PAYLOAD.to_owned()),
    );
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call(
            "/spend/logs/ui/req-1?start_date=bad",
            Some(&internal("alice")),
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json(),
        json(&format!(r#"{{"detail":{{"error":"{NO_DATABASE}"}}}}"#))
    );
    assert!(seen(&events).is_empty());
}

#[tokio::test]
async fn a_foreign_id_is_refused_before_its_dates_are_read() {
    let mut fixture = Fixture::new(Some(vec![stored_row("req-1", None, Some("mallory"))]));
    fixture.logger(
        FakeKind::Payload,
        "first",
        Answer::Found(OWN_PAYLOAD.to_owned()),
    );
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call(
            "/spend/logs/ui/req-1?start_date=not-a-date",
            Some(&internal("alice")),
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json(),
        json(r#"{"detail":{"error":"Not authorized to view spend log for request_id=req-1"}}"#)
    );
    assert_eq!(seen(&events), ["owners req-1"]);
}

#[rstest]
#[case::closed_pool(
    VisibilityError::from(DbError::Pool { source: PoolFailure { driver: PoolError::Closed } }),
    StatusCode::SERVICE_UNAVAILABLE,
    UNAVAILABLE
)]
#[case::team_query(
    VisibilityError::Team(Box::new(TeamQueryError::from(DbError::NoDbConnected))),
    StatusCode::SERVICE_UNAVAILABLE,
    UNAVAILABLE
)]
#[case::team_list(
    VisibilityError::TeamList(Box::new(TeamReadError::Database(DbError::NoDbConnected))),
    StatusCode::SERVICE_UNAVAILABLE,
    UNAVAILABLE
)]
#[case::data_error(
    VisibilityError::from(DbError::CreateNull),
    StatusCode::INTERNAL_SERVER_ERROR,
    INTERNAL_ERROR
)]
#[tokio::test]
async fn failed_payload_reads_use_the_shared_error_envelope(
    #[case] error: VisibilityError,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let mut fixture = Fixture::new(Some(vec![stored_row("req-1", None, Some("alice"))]));
    fixture.payload_error = Some(error);
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call("/spend/logs/ui/req-1", Some(&internal("alice")))
        .await;
    assert_eq!(seen(&events), ["owners req-1", "payload_rows req-1"]);
    assert_eq!(reply.status, status);
    assert_eq!(reply.json(), json(expected));
}

#[rstest]
#[case::statement_timeout(
    "57014",
    "canceling statement due to statement timeout",
    Some((ErrorType::Read, "")),
    StatusCode::SERVICE_UNAVAILABLE,
    UNAVAILABLE
)]
#[case::stale_plan(
    "0A000",
    "Cached Plan Must Not Change Result Type",
    Some((ErrorType::RawQuery, "cached plan must not change result type")),
    StatusCode::SERVICE_UNAVAILABLE,
    UNAVAILABLE
)]
#[case::user_cancel(
    "57014",
    "canceling statement due to user request",
    None,
    StatusCode::INTERNAL_SERVER_ERROR,
    INTERNAL_ERROR
)]
#[case::unsupported_feature(
    "0A000",
    "unsupported operation",
    None,
    StatusCode::INTERNAL_SERVER_ERROR,
    INTERNAL_ERROR
)]
#[tokio::test]
async fn payload_reads_classify_and_redact_postgres_diagnostics(
    #[case] code: &str,
    #[case] diagnostic: &str,
    #[case] expected_fault: Option<(ErrorType, &str)>,
    #[case] status: StatusCode,
    #[case] body: &str,
) {
    let postgres = database().await;
    let settings = postgres.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(settings, NoTls))
        .build()
        .unwrap();
    let sql = format!(
        "DO $$ BEGIN RAISE EXCEPTION 'private row: {diagnostic}' USING ERRCODE = '{code}'; END; $$;"
    );
    let driver = pool
        .get()
        .await
        .unwrap()
        .batch_execute(&sql)
        .await
        .unwrap_err();
    assert_eq!(driver.code().unwrap().code(), code);
    let native = backend(driver);
    let fault = database_outage(&native);
    assert_eq!(
        fault
            .as_ref()
            .map(|error| (error.error_type, error.message.as_str())),
        expected_fault
    );
    let mut fixture = Fixture::new(Some(Vec::new()));
    fixture.payload_error = Some(VisibilityError::from(native));
    let reply = fixture.call("/spend/logs/ui/req-1", Some(&admin())).await;
    assert_eq!(reply.status, status);
    assert_eq!(reply.json(), json(body));
    pool.close();
    postgres.close_async().await.unwrap();
}

#[rstest]
#[case::owner_with_bad_start(internal("alice"), "start_date=2025-01-01")]
#[case::owner_with_bad_end(
    internal("alice"),
    "start_date=2025-01-01%2000:00:00&end_date=2025-01-02T00:00:00"
)]
#[case::admin_with_bad_start(admin(), "start_date=")]
#[tokio::test]
async fn an_authorized_bad_date_is_a_server_error(#[case] caller: Principal, #[case] query: &str) {
    let mut fixture = Fixture::new(Some(vec![stored_row("req-1", None, Some("alice"))]));
    fixture.logger(
        FakeKind::Payload,
        "first",
        Answer::Found(OWN_PAYLOAD.to_owned()),
    );
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call(&format!("/spend/logs/ui/req-1?{query}"), Some(&caller))
        .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.json(), json(INTERNAL_ERROR));
    assert!(
        seen(&events)
            .iter()
            .all(|event| !event.starts_with("callback"))
    );
}

#[tokio::test]
async fn asks_callbacks_in_order_and_serves_the_first_payload() {
    let mut fixture = Fixture::new(Some(vec![stored_row("req-1", None, Some("alice"))]));
    fixture.logger(FakeKind::Payload, "first", Answer::Missing);
    fixture.logger(
        FakeKind::Payload,
        "second",
        Answer::Found(OWN_PAYLOAD.to_owned()),
    );
    fixture.logger(
        FakeKind::Payload,
        "third",
        Answer::Found(FOREIGN_PAYLOAD.to_owned()),
    );
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call(
            "/spend/logs/ui/req-1?start_date=2025-01-02%2003:04:05&end_date=2025-01-03+00:00:00",
            Some(&internal("alice")),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), json(OWN_PAYLOAD));
    let window = r#"Some("2025-01-02T03:04:05+00:00") Some("2025-01-03T00:00:00+00:00")"#;
    assert_eq!(
        seen(&events),
        [
            "owners req-1".to_owned(),
            "payload_rows req-1".to_owned(),
            format!("callback first req-1 {window}"),
            format!("callback second req-1 {window}"),
        ]
    );
}

#[tokio::test]
async fn a_failing_callback_is_a_server_error() {
    let mut fixture = Fixture::new(Some(vec![stored_row("req-1", None, Some("alice"))]));
    fixture.logger(FakeKind::Payload, "first", Answer::Fails);
    fixture.logger(
        FakeKind::Payload,
        "second",
        Answer::Found(OWN_PAYLOAD.to_owned()),
    );
    let reply = fixture
        .call("/spend/logs/ui/req-1", Some(&internal("alice")))
        .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.json(), json(INTERNAL_ERROR));
}

#[tokio::test]
async fn a_foreign_payload_under_a_shared_call_id_is_refused() {
    let rows = vec![
        stored_row("req-own", Some("call-shared"), Some("alice")),
        stored_row("req-foreign", Some("call-shared"), Some("mallory")),
    ];
    let mut fixture = Fixture::new(Some(rows));
    fixture.logger(
        FakeKind::Payload,
        "first",
        Answer::Found(FOREIGN_PAYLOAD.to_owned()),
    );
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call("/spend/logs/ui/call-shared", Some(&internal("alice")))
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json(),
        json(
            r#"{"detail":{"error":"Not authorized to view spend log for request_id=call-shared"}}"#
        )
    );
    assert!(seen(&events).contains(&"callback first req-own None None".to_owned()));
}

#[rstest]
#[case::admin(admin())]
#[case::viewer(viewer())]
#[tokio::test]
async fn an_admin_is_served_any_callback_payload(#[case] caller: Principal) {
    let mut fixture = Fixture::new(Some(vec![stored_row("req-1", None, Some("mallory"))]));
    fixture.logger(
        FakeKind::Payload,
        "first",
        Answer::Found(FOREIGN_PAYLOAD.to_owned()),
    );
    let events = Arc::clone(&fixture.events);
    let reply = fixture.call("/spend/logs/ui/req-1", Some(&caller)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), json(FOREIGN_PAYLOAD));
    assert_eq!(
        seen(&events),
        ["payload_rows req-1", "callback first req-1 None None"]
    );
}

#[rstest]
#[case::payload(Answer::Found(FOREIGN_PAYLOAD.to_owned()), FOREIGN_PAYLOAD)]
#[case::nothing(Answer::Missing, "null")]
#[tokio::test]
async fn an_admin_without_a_database_reads_callbacks_by_the_url_id(
    #[case] answer: Answer,
    #[case] expected: &str,
) {
    let mut fixture = Fixture::new(None);
    fixture.logger(FakeKind::Payload, "first", answer);
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call(
            "/spend/logs/ui/call-7?end_date=1999-01-01%2000:00:00&end_date=2025-05-06%2007:08:09",
            Some(&admin()),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), json(expected));
    assert_eq!(
        seen(&events),
        [r#"callback first call-7 None Some("2025-05-06T07:08:09+00:00")"#]
    );
}

#[tokio::test]
async fn the_exact_request_id_outranks_a_colliding_call_id() {
    let mut own = stored_row("req-a", Some("req-b"), Some("alice"));
    own.row.messages = Some(json(r#""by call id""#));
    let mut exact = stored_row("req-b", None, Some("alice"));
    exact.row.messages = Some(json(r#""by request id""#));
    let mut fixture = Fixture::new(Some(vec![own, exact]));
    fixture.logger(FakeKind::Payload, "first", Answer::Missing);
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call("/spend/logs/ui/req-b", Some(&internal("alice")))
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.json(),
        json(
            r#"{"messages":"by request id","response":{"id":"resp"},"proxy_server_request":{"model":"m"}}"#
        )
    );
    assert!(seen(&events).contains(&"callback first req-b None None".to_owned()));
}

#[tokio::test]
async fn a_call_id_lookup_asks_callbacks_for_the_stored_request_id() {
    let mut fixture = Fixture::new(Some(vec![stored_row(
        "req-9",
        Some("call-9"),
        Some("alice"),
    )]));
    fixture.logger(
        FakeKind::Payload,
        "first",
        Answer::Found(OWN_PAYLOAD.to_owned()),
    );
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call("/spend/logs/ui/call-9", Some(&internal("alice")))
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), json(OWN_PAYLOAD));
    assert!(seen(&events).contains(&"callback first req-9 None None".to_owned()));
}

#[tokio::test]
async fn no_payload_and_no_row_answers_null() {
    let mut fixture = Fixture::new(Some(Vec::new()));
    fixture.logger(FakeKind::Payload, "first", Answer::Missing);
    let reply = fixture
        .call("/spend/logs/ui/req-gone", Some(&admin()))
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, b"null");
}

#[tokio::test]
async fn a_row_without_a_callback_payload_is_resolved_through_cold_storage() {
    let mut placeholder = stored_row("req-1", None, Some("alice"));
    placeholder.row.messages = Some(json(r#""{}""#));
    placeholder.row.response = Some(json(r#""{}""#));
    placeholder.row.proxy_server_request = Some(json(r#""{}""#));
    placeholder.row.metadata = Some(json(r#""{\"cold_storage_object_key\":\"k-1\"}""#));
    let mut fixture = Fixture::new(Some(vec![placeholder]));
    fixture.logger(
        FakeKind::Cold,
        "s3_v2",
        Answer::Found(r#"{"messages":["cold"],"response":"cold"}"#.to_owned()),
    );
    let events = Arc::clone(&fixture.events);
    let reply = fixture
        .call("/spend/logs/ui/req-1", Some(&internal("alice")))
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.json(),
        json(r#"{"messages":["cold"],"response":"cold","proxy_server_request":null}"#)
    );
    assert_eq!(
        seen(&events).last().map(String::as_str),
        Some("cold s3_v2 k-1")
    );
}
