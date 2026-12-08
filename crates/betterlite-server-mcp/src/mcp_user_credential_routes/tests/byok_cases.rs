use axum::http::StatusCode;

use super::support::{
    ADMIN, Harness, MEMBER, NO_USER, OTHER_MEMBER, PLAIN_SERVER, VIEW_ONLY, byok_uri, call,
    context, delete, post,
};

const ADMIN_DETAIL: &str = "Proxy admin access required to revoke another user's MCP credential.";
const MISSING_USER: &str = "User ID not found in token";
const BYOK_DETAIL: &str = "This MCP server does not support BYOK credentials";
const DATABASE_DETAIL: &str = "Database not connected. Connect a database to your proxy";
const FORBIDDEN_DETAIL: &str = "User does not have permission to access mcp server with id srv-byok. You can only manage mcp servers that you have access to.";

#[tokio::test]
async fn a_missing_database_is_a_500_with_the_litellm_detail() {
    let harness = Harness::new().without_database();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret"}"#,
        ),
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
async fn delete_without_a_database_is_a_500() {
    let harness = Harness::new().without_database();
    let reply = call(
        harness.router(),
        delete(&byok_uri("srv-byok"), Some(&context(MEMBER))),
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
async fn post_an_unknown_server_is_forbidden_for_a_member() {
    let harness = Harness::new().unknown_server();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(FORBIDDEN_DETAIL)
    );
    assert_eq!(harness.journal(), ["lookup:srv-byok"]);
    assert!(!harness.store().has_row("user-1", "srv-byok"));
}

#[tokio::test]
async fn post_an_unknown_server_is_not_found_for_an_admin() {
    let harness = Harness::new().unknown_server();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(ADMIN)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some("MCP Server srv-byok not found")
    );
    assert_eq!(harness.journal(), ["lookup:srv-byok"]);
}

#[tokio::test]
async fn post_a_denied_server_is_forbidden() {
    let harness = Harness::new().denying_access();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(harness.journal(), ["lookup:srv-byok", "access:srv-byok"]);
}

#[tokio::test]
async fn post_a_failing_lookup_is_a_500() {
    let harness = Harness::new().failing_lookup();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().message, "Internal server error");
    assert_eq!(reply.error().kind, "internal_server_error");
    assert_eq!(harness.journal(), ["lookup:srv-byok"]);
}

#[tokio::test]
async fn post_a_failing_access_check_is_a_500() {
    let harness = Harness::new().failing_access();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.journal(), ["lookup:srv-byok", "access:srv-byok"]);
}

#[tokio::test]
async fn post_a_server_without_byok_is_a_400() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(BYOK_DETAIL)
    );
    assert_eq!(harness.journal(), ["lookup:srv-plain", "access:srv-plain"]);
    assert!(!harness.store().has_row("user-1", "srv-plain"));
}

#[tokio::test]
async fn post_checks_the_byok_flag_before_the_user_id() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-plain"),
            Some(&context(NO_USER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(BYOK_DETAIL)
    );
}

#[tokio::test]
async fn post_without_a_user_id_is_a_400() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(NO_USER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(MISSING_USER)
    );
    assert_eq!(harness.journal(), ["lookup:srv-byok"]);
}

#[tokio::test]
async fn post_an_empty_user_id_is_a_400() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(r#"{"user_id":""}"#)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(MISSING_USER)
    );
    assert_eq!(harness.journal(), ["lookup:srv-byok", "access:srv-byok"]);
    assert!(!harness.store().has_row("", "srv-byok"));
}

#[tokio::test]
async fn post_stores_then_invalidates_the_byok_cache() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret","save":true}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text_at("server_id"), "srv-byok");
    assert!(reply.bool_at("has_credential"));
    assert!(harness.store().has_row("user-1", "srv-byok"));
    assert_eq!(
        harness.journal(),
        [
            "lookup:srv-byok",
            "access:srv-byok",
            "store_byok:user-1:srv-byok",
            "byok:user-1:srv-byok"
        ]
    );
}

#[tokio::test]
async fn post_save_false_writes_and_invalidates_nothing() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret","save":false}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(!reply.bool_at("has_credential"));
    assert!(!harness.store().has_row("user-1", "srv-byok"));
    assert_eq!(harness.journal(), ["lookup:srv-byok", "access:srv-byok"]);
}

#[tokio::test]
async fn post_a_failing_store_is_a_500_without_invalidation() {
    let harness = Harness::new();
    harness.store().fail_store();
    let reply = call(
        harness.router(),
        post(
            &byok_uri("srv-byok"),
            Some(&context(MEMBER)),
            r#"{"credential":"secret"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        harness.journal(),
        [
            "lookup:srv-byok",
            "access:srv-byok",
            "store_byok:user-1:srv-byok"
        ]
    );
    assert_eq!(harness.events_starting("byok:"), 0);
}

#[tokio::test]
async fn delete_removes_a_byok_row_and_invalidates_it() {
    let harness = Harness::new();
    harness.store().seed_byok("user-1", "srv-byok");
    let reply = call(
        harness.router(),
        delete(&byok_uri("srv-byok"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text_at("server_id"), "srv-byok");
    assert!(!reply.bool_at("has_credential"));
    assert!(!harness.store().has_row("user-1", "srv-byok"));
    assert_eq!(
        harness.journal(),
        ["delete:user-1:srv-byok", "byok:user-1:srv-byok"]
    );
}

#[tokio::test]
async fn delete_removes_an_oauth_row_too() {
    let harness = Harness::new();
    harness.store().seed_oauth("user-1", "srv-byok", None, None);
    let reply = call(
        harness.router(),
        delete(&byok_uri("srv-byok"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(!harness.store().has_row("user-1", "srv-byok"));
    assert_eq!(
        harness.journal(),
        ["delete:user-1:srv-byok", "byok:user-1:srv-byok"]
    );
}

#[tokio::test]
async fn delete_of_a_missing_row_still_invalidates() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        delete(&byok_uri("srv-byok"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(!reply.bool_at("has_credential"));
    assert_eq!(
        harness.journal(),
        ["delete:user-1:srv-byok", "byok:user-1:srv-byok"]
    );
}

#[tokio::test]
async fn delete_never_authorizes_the_server() {
    let harness = Harness::new().unknown_server();
    harness.store().seed_byok("user-1", "srv-byok");
    let reply = call(
        harness.router(),
        delete(&byok_uri("srv-byok"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(!harness.store().has_row("user-1", "srv-byok"));
    assert_eq!(
        harness.journal(),
        ["delete:user-1:srv-byok", "byok:user-1:srv-byok"]
    );
}

#[tokio::test]
async fn delete_names_another_user_for_an_admin() {
    let harness = Harness::new();
    harness.store().seed_byok("user-2", "srv-byok");
    let uri = format!("{}?user_id=user-2", byok_uri("srv-byok"));
    let reply = call(harness.router(), delete(&uri, Some(&context(ADMIN)))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(!harness.store().has_row("user-2", "srv-byok"));
    assert_eq!(
        harness.journal(),
        ["delete:user-2:srv-byok", "byok:user-2:srv-byok"]
    );
}

#[tokio::test]
async fn delete_names_another_user_for_a_member_is_forbidden() {
    let harness = Harness::new();
    let uri = format!("{}?user_id=user-2", byok_uri("srv-byok"));
    let reply = call(harness.router(), delete(&uri, Some(&context(MEMBER)))).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(ADMIN_DETAIL)
    );
    assert!(harness.journal().is_empty());
}

#[tokio::test]
async fn delete_names_another_user_for_a_view_only_admin_is_forbidden() {
    let harness = Harness::new();
    let uri = format!("{}?user_id=user-2", byok_uri("srv-byok"));
    let reply = call(harness.router(), delete(&uri, Some(&context(VIEW_ONLY)))).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(ADMIN_DETAIL)
    );
}

#[tokio::test]
async fn delete_names_the_caller_for_a_member() {
    let harness = Harness::new();
    let uri = format!("{}?user_id=user-1", byok_uri("srv-byok"));
    let reply = call(harness.router(), delete(&uri, Some(&context(MEMBER)))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        harness.journal(),
        ["delete:user-1:srv-byok", "byok:user-1:srv-byok"]
    );
}

#[tokio::test]
async fn delete_names_the_callers_own_id_for_a_second_member() {
    let harness = Harness::new();
    let uri = format!("{}?user_id=user-2", byok_uri("srv-byok"));
    let reply = call(harness.router(), delete(&uri, Some(&context(OTHER_MEMBER)))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        harness.journal(),
        ["delete:user-2:srv-byok", "byok:user-2:srv-byok"]
    );
}

#[tokio::test]
async fn delete_without_a_user_id_is_a_400() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        delete(&byok_uri("srv-byok"), Some(&context(NO_USER))),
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
async fn delete_a_failing_store_is_a_500_without_invalidation() {
    let harness = Harness::new();
    harness.store().fail_deletes();
    let reply = call(
        harness.router(),
        delete(&byok_uri("srv-byok"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.journal(), ["delete:user-1:srv-byok"]);
    assert_eq!(harness.events_starting("byok:"), 0);
}
