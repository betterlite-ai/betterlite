use axum::http::StatusCode;

use super::support::{Harness, MEMBER, NO_USER, at_time, call, context, get, now, status_uri};

const MISSING_USER: &str = "User ID not found in token";
const DATABASE_DETAIL: &str = "Database not connected. Connect a database to your proxy";

#[tokio::test]
async fn status_without_a_row_answers_false() {
    let harness = Harness::new().unknown_server();
    let reply = call(
        harness.router(),
        get(&status_uri("srv-ghost"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text_at("server_id"), "srv-ghost");
    assert!(!reply.bool_at("has_credential"));
    assert!(reply.null_at("expires_at"));
    assert!(!reply.bool_at("is_expired"));
    assert!(reply.null_at("connected_at"));
    assert_eq!(harness.journal(), ["get_oauth:user-1:srv-ghost"]);
}

#[tokio::test]
async fn status_reports_the_raw_times_without_authorizing_the_server() {
    let harness = Harness::new().unknown_server();
    harness.store().seed_oauth(
        "user-1",
        "srv-plain",
        Some("2026-06-01T13:00:00+00:00"),
        Some("2026-05-01T00:00:00+00:00"),
    );
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.bool_at("has_credential"));
    assert_eq!(reply.text_at("expires_at"), "2026-06-01T13:00:00+00:00");
    assert_eq!(reply.text_at("connected_at"), "2026-05-01T00:00:00+00:00");
    assert!(!reply.bool_at("is_expired"));
    assert_eq!(harness.journal(), ["get_oauth:user-1:srv-plain"]);
}

#[tokio::test]
async fn status_flags_a_past_expiry() {
    let harness = Harness::new();
    harness.store().seed_oauth(
        "user-1",
        "srv-plain",
        Some("2020-01-01T00:00:00+00:00"),
        None,
    );
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.bool_at("is_expired"));
}

#[tokio::test]
async fn status_treats_the_exact_expiry_instant_as_live() {
    let harness = Harness::new().at(now());
    harness.store().seed_oauth(
        "user-1",
        "srv-plain",
        Some("2026-06-01T12:00:00+00:00"),
        None,
    );
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert!(!reply.bool_at("is_expired"));
}

#[tokio::test]
async fn status_uses_the_injected_clock() {
    let harness = Harness::new().at(at_time("2026-06-01T13:00:00+00:00"));
    harness.store().seed_oauth(
        "user-1",
        "srv-plain",
        Some("2026-06-01T12:00:00+00:00"),
        None,
    );
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert!(reply.bool_at("is_expired"));
}

#[tokio::test]
async fn status_ignores_an_unparsable_expiry() {
    let harness = Harness::new();
    harness
        .store()
        .seed_oauth("user-1", "srv-plain", Some("not-a-time"), None);
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text_at("expires_at"), "not-a-time");
    assert!(!reply.bool_at("is_expired"));
}

#[tokio::test]
async fn status_ignores_a_zone_less_expiry() {
    let harness = Harness::new();
    harness
        .store()
        .seed_oauth("user-1", "srv-plain", Some("2020-01-01T00:00:00"), None);
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert!(!reply.bool_at("is_expired"));
}

#[tokio::test]
async fn status_ignores_an_offset_without_a_colon() {
    let harness = Harness::new();
    harness.store().seed_oauth(
        "user-1",
        "srv-plain",
        Some("2020-01-01T00:00:00+0000"),
        None,
    );
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(!reply.bool_at("is_expired"));
}

#[tokio::test]
async fn status_flags_a_space_separated_expiry_as_expired() {
    let harness = Harness::new();
    harness.store().seed_oauth(
        "user-1",
        "srv-plain",
        Some("2020-01-01 00:00:00+00:00"),
        None,
    );
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.bool_at("is_expired"));
}

#[tokio::test]
async fn status_without_a_user_id_is_a_400() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(NO_USER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(MISSING_USER)
    );
    assert!(harness.journal().is_empty());
}

#[tokio::test]
async fn status_without_a_database_is_a_500() {
    let harness = Harness::new().without_database();
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(DATABASE_DETAIL)
    );
    assert!(harness.journal().is_empty());
}

#[tokio::test]
async fn status_a_failing_read_is_a_500() {
    let harness = Harness::new();
    harness.store().fail_reads();
    let reply = call(
        harness.router(),
        get(&status_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.journal(), ["get_oauth:user-1:srv-plain"]);
}
