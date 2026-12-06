#![cfg(test)]

use axum::http::StatusCode;

use super::support::{
    FakeCloudZero, admin, call, internal_user, post_request, put_request, stored_settings,
};

#[tokio::test]
async fn malformed_update_body_is_a_validation_error() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(admin()), "{not json"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "json_invalid");
    assert_eq!(issues[0].loc, vec![String::from("body")]);
    assert_eq!(issues[0].msg, "JSON decode error");
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn malformed_empty_body_is_a_missing_body() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(admin()), ""),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].loc, vec![String::from("body")]);
    assert_eq!(issues[0].msg, "Field required");
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn malformed_body_with_trailing_bytes_is_an_invalid_json_error() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request(
            "/cloudzero/settings",
            Some(admin()),
            r#"{"api_key": "sk-new"} {}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "json_invalid");
    assert_eq!(issues[0].loc, vec![String::from("body")]);
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn malformed_init_body_names_the_missing_field() {
    let fake = FakeCloudZero::default();
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/init", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(
        issues[0].loc,
        vec![String::from("body"), String::from("api_key")]
    );
    assert_eq!(issues[0].msg, "Field required");
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn malformed_init_body_with_an_unknown_field_is_refused() {
    let fake = FakeCloudZero::default();
    let body = r#"{"api_key": "sk-key", "connection_id": "connection-3", "timezone": "UTC", "region": "eu"}"#;
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/init", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn malformed_init_body_names_the_field() {
    let fake = FakeCloudZero::default();
    let body = r#"{"api_key": 5, "connection_id": "connection-3"}"#;
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/init", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(
        issues[0].loc,
        vec![String::from("body"), String::from("api_key")]
    );
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn malformed_export_body_names_the_limit() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/export", Some(admin()), r#"{"limit": "many"}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(
        issues[0].loc,
        vec![String::from("body"), String::from("limit")]
    );
    assert!(fake.export_calls().is_empty());
}

#[tokio::test]
async fn malformed_unknown_operation_is_a_validation_error() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        post_request(
            "/cloudzero/export",
            Some(admin()),
            r#"{"operation": "delete_all"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(
        issues[0].loc,
        vec![String::from("body"), String::from("operation")]
    );
    assert!(fake.export_calls().is_empty());
}

#[tokio::test]
async fn malformed_body_is_checked_before_the_handler_role() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(internal_user()), "{not json"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn malformed_body_requires_a_caller_first() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", None, "{not json"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}
