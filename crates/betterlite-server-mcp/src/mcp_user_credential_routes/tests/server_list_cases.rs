use axum::http::StatusCode;

use super::support::{
    ADMIN, Harness, MEMBER, VIEW_ONLY, call, context, field_text, get, server_list_uri,
};

const ADMIN_DETAIL: &str = "Admin access required to view MCP server user credentials.";

#[tokio::test]
async fn server_list_admin_sees_every_credential() {
    let harness = Harness::new();
    harness.store().seed_byok("user-1", "srv-byok");
    harness.store().seed_oauth(
        "user-2",
        "srv-byok",
        Some("2026-07-01T00:00:00+00:00"),
        None,
    );
    let reply = call(
        harness.router(),
        get(&server_list_uri("srv-byok"), Some(&context(ADMIN))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let items = reply.objects();
    assert_eq!(items.len(), 2);
    assert_eq!(field_text(&items[0], "user_id"), "user-1");
    assert_eq!(field_text(&items[0], "credential_type"), "byok");
    assert_eq!(field_text(&items[1], "user_id"), "user-2");
    assert_eq!(field_text(&items[1], "credential_type"), "oauth2");
    assert_eq!(
        field_text(&items[1], "expires_at"),
        "2026-07-01T00:00:00+00:00"
    );
    assert!(!reply.text().contains("seeded-access-token"));
    assert_eq!(harness.journal(), ["list_server:srv-byok"]);
}

#[tokio::test]
async fn server_list_view_only_sees_every_credential() {
    let harness = Harness::new();
    harness.store().seed_byok("user-1", "srv-byok");
    let reply = call(
        harness.router(),
        get(&server_list_uri("srv-byok"), Some(&context(VIEW_ONLY))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.objects().len(), 1);
}

#[tokio::test]
async fn server_list_member_is_forbidden() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        get(&server_list_uri("srv-byok"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(ADMIN_DETAIL)
    );
    assert!(harness.journal().is_empty());
}

#[tokio::test]
async fn server_list_checks_the_role_before_the_database() {
    let harness = Harness::new().without_database();
    let reply = call(
        harness.router(),
        get(&server_list_uri("srv-byok"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(ADMIN_DETAIL)
    );
}

#[tokio::test]
async fn server_list_unknown_server_is_empty() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        get(&server_list_uri("srv-unknown"), Some(&context(ADMIN))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text(), "[]");
    assert_eq!(harness.journal(), ["list_server:srv-unknown"]);
}

#[tokio::test]
async fn server_list_without_a_database_is_a_500() {
    let harness = Harness::new().without_database();
    let reply = call(
        harness.router(),
        get(&server_list_uri("srv-byok"), Some(&context(ADMIN))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some("Database not connected. Connect a database to your proxy")
    );
    assert!(harness.journal().is_empty());
}

#[tokio::test]
async fn server_list_failure_is_a_500() {
    let harness = Harness::new();
    harness.store().fail_lists();
    let reply = call(
        harness.router(),
        get(&server_list_uri("srv-byok"), Some(&context(ADMIN))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.journal(), ["list_server:srv-byok"]);
}

#[tokio::test]
async fn server_list_returns_the_b4713_item_shape() {
    let harness = Harness::new();
    harness.store().seed_byok("user-1", "srv-byok");
    let reply = call(
        harness.router(),
        get(&server_list_uri("srv-byok"), Some(&context(ADMIN))),
    )
    .await;
    assert_eq!(
        reply.text(),
        r#"[{"user_id":"user-1","credential_type":"byok","expires_at":null,"connected_at":null,"updated_at":"2026-01-01T00:00:00+00:00"}]"#
    );
}
