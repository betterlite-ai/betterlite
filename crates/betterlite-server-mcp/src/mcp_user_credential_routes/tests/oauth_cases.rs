use axum::http::StatusCode;
use serde::Deserialize;

use super::support::{
    ADMIN, AUDIT_BINDING, ENFORCED_BINDING, Harness, MEMBER, NO_USER, PLAIN_SERVER, call, context,
    delete, oauth_uri, post, secret_text,
};

const MISSING_USER: &str = "User ID not found in token";
const ADMIN_DETAIL: &str = "Proxy admin access required to revoke another user's MCP credential.";
const DATABASE_DETAIL: &str = "Database not connected. Connect a database to your proxy";
const BINDING_DESCRIPTION: &str = "Direct credential storage is disabled for this server: its OAuth identity binding is enforced and this endpoint cannot validate the token's principal. Complete the OAuth flow through the gateway instead.";

#[derive(Deserialize)]
struct BindingEnvelope {
    detail: BindingDetail,
}

#[derive(Deserialize)]
struct BindingDetail {
    error: String,
    error_description: String,
    server_id: String,
    credential_stored: bool,
}

#[tokio::test]
async fn post_stores_the_token_and_reads_back_the_expiry() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","refresh_token":"rt","expires_in":3600,"scopes":["read","write"]}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text_at("server_id"), "srv-plain");
    assert!(reply.bool_at("has_credential"));
    assert_eq!(reply.text_at("expires_at"), "stored+3600s");
    assert!(!reply.bool_at("is_expired"));
    assert!(reply.null_at("connected_at"));
    assert_eq!(
        harness.journal(),
        [
            "lookup:srv-plain",
            "access:srv-plain",
            "store_oauth:user-1:srv-plain",
            "tokens:user-1:srv-plain",
            "get_oauth:user-1:srv-plain"
        ]
    );
}

#[tokio::test]
async fn post_hands_the_token_fields_to_the_store() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at","refresh_token":"rt","expires_in":3600,"scopes":["read","write"]}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let requests = harness.store().oauth_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].user_id, "user-1");
    assert_eq!(requests[0].server_id, "srv-plain");
    assert_eq!(secret_text(&requests[0].access_token), "at");
    assert_eq!(
        requests[0]
            .refresh_token
            .as_ref()
            .map(secret_text)
            .as_deref(),
        Some("rt")
    );
    assert_eq!(requests[0].expires_in, Some(3600));
    assert_eq!(
        requests[0].scopes,
        Some(vec![String::from("read"), String::from("write")])
    );
    assert!(!requests[0].skip_byok_guard);
    assert!(requests[0].identity_binding_proof.is_none());
}

#[tokio::test]
async fn post_without_an_expiry_answers_a_null() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(reply.null_at("expires_at"));
    assert_eq!(harness.store().oauth_requests()[0].expires_in, None);
}

#[tokio::test]
async fn post_an_enforced_binding_is_a_403_and_stores_nothing() {
    let harness = Harness::new()
        .for_server(PLAIN_SERVER)
        .with_registry_servers(vec![ENFORCED_BINDING]);
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    let envelope: BindingEnvelope = reply.json();
    assert_eq!(envelope.detail.error, "oauth_identity_binding_enforced");
    assert_eq!(envelope.detail.error_description, BINDING_DESCRIPTION);
    assert_eq!(envelope.detail.server_id, "srv-plain");
    assert!(!envelope.detail.credential_stored);
    assert_eq!(harness.journal(), ["lookup:srv-plain", "access:srv-plain"]);
    assert_eq!(harness.events_starting("store_oauth:"), 0);
    assert_eq!(harness.events_starting("tokens:"), 0);
}

#[tokio::test]
async fn post_an_audit_binding_stores_the_token() {
    let harness = Harness::new()
        .for_server(PLAIN_SERVER)
        .with_registry_servers(vec![AUDIT_BINDING]);
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(harness.events_starting("store_oauth:"), 1);
}

#[tokio::test]
async fn post_checks_the_binding_before_the_user_id() {
    let harness = Harness::new()
        .for_server(PLAIN_SERVER)
        .with_registry_servers(vec![ENFORCED_BINDING]);
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(NO_USER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    let envelope: BindingEnvelope = reply.json();
    assert_eq!(envelope.detail.error, "oauth_identity_binding_enforced");
}

#[tokio::test]
async fn post_without_a_user_id_is_a_400() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(NO_USER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(MISSING_USER)
    );
    assert_eq!(harness.events_starting("store_oauth:"), 0);
}

#[tokio::test]
async fn post_a_byok_row_blocks_the_write() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    harness.store().seed_byok("user-1", "srv-plain");
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        harness.journal(),
        [
            "lookup:srv-plain",
            "access:srv-plain",
            "store_oauth:user-1:srv-plain"
        ]
    );
    assert_eq!(harness.events_starting("tokens:"), 0);
    assert!(harness.store().has_row("user-1", "srv-plain"));
}

#[tokio::test]
async fn post_without_a_database_is_a_500() {
    let harness = Harness::new().without_database();
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at"}"#,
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
async fn post_an_unknown_server_is_forbidden_for_a_member() {
    let harness = Harness::new().unknown_server();
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(harness.journal(), ["lookup:srv-plain"]);
}

#[tokio::test]
async fn post_an_unknown_server_is_not_found_for_an_admin() {
    let harness = Harness::new().unknown_server();
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(ADMIN)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some("MCP Server srv-plain not found")
    );
}

#[tokio::test]
async fn post_a_denied_server_is_forbidden() {
    let harness = Harness::new().for_server(PLAIN_SERVER).denying_access();
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(harness.journal(), ["lookup:srv-plain", "access:srv-plain"]);
}

#[tokio::test]
async fn post_a_failing_store_is_a_500() {
    let harness = Harness::new().for_server(PLAIN_SERVER);
    harness.store().fail_store();
    let reply = call(
        harness.router(),
        post(
            &oauth_uri("srv-plain"),
            Some(&context(MEMBER)),
            r#"{"access_token":"at"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.events_starting("tokens:"), 0);
}

#[tokio::test]
async fn delete_removes_an_oauth_row_and_invalidates_it() {
    let harness = Harness::new();
    harness
        .store()
        .seed_oauth("user-1", "srv-plain", None, None);
    let reply = call(
        harness.router(),
        delete(&oauth_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text_at("server_id"), "srv-plain");
    assert!(!reply.bool_at("has_credential"));
    assert!(reply.null_at("expires_at"));
    assert!(reply.null_at("connected_at"));
    assert!(!harness.store().has_row("user-1", "srv-plain"));
    assert_eq!(
        harness.journal(),
        [
            "get_oauth:user-1:srv-plain",
            "delete:user-1:srv-plain",
            "tokens:user-1:srv-plain"
        ]
    );
}

#[tokio::test]
async fn delete_keeps_a_byok_row() {
    let harness = Harness::new();
    harness.store().seed_byok("user-1", "srv-plain");
    let reply = call(
        harness.router(),
        delete(&oauth_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(harness.store().has_row("user-1", "srv-plain"));
    assert_eq!(harness.journal(), ["get_oauth:user-1:srv-plain"]);
}

#[tokio::test]
async fn delete_of_a_missing_row_is_a_no_op() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        delete(&oauth_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(harness.journal(), ["get_oauth:user-1:srv-plain"]);
    assert_eq!(harness.events_starting("tokens:"), 0);
}

#[tokio::test]
async fn delete_names_another_user_for_an_admin() {
    let harness = Harness::new();
    harness
        .store()
        .seed_oauth("user-2", "srv-plain", None, None);
    let uri = format!("{}?user_id=user-2", oauth_uri("srv-plain"));
    let reply = call(harness.router(), delete(&uri, Some(&context(ADMIN)))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(!harness.store().has_row("user-2", "srv-plain"));
    assert_eq!(
        harness.journal(),
        [
            "get_oauth:user-2:srv-plain",
            "delete:user-2:srv-plain",
            "tokens:user-2:srv-plain"
        ]
    );
}

#[tokio::test]
async fn delete_names_another_user_for_a_member_is_forbidden() {
    let harness = Harness::new();
    let uri = format!("{}?user_id=user-2", oauth_uri("srv-plain"));
    let reply = call(harness.router(), delete(&uri, Some(&context(MEMBER)))).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some(ADMIN_DETAIL)
    );
    assert!(harness.journal().is_empty());
}

#[tokio::test]
async fn delete_without_a_user_id_is_a_400() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        delete(&oauth_uri("srv-plain"), Some(&context(NO_USER))),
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
async fn delete_without_a_database_is_a_500() {
    let harness = Harness::new().without_database();
    let reply = call(
        harness.router(),
        delete(&oauth_uri("srv-plain"), Some(&context(MEMBER))),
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
async fn delete_a_failing_read_is_a_500() {
    let harness = Harness::new();
    harness.store().fail_reads();
    let reply = call(
        harness.router(),
        delete(&oauth_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.journal(), ["get_oauth:user-1:srv-plain"]);
}

#[tokio::test]
async fn delete_a_failing_delete_is_a_500_without_invalidation() {
    let harness = Harness::new();
    harness
        .store()
        .seed_oauth("user-1", "srv-plain", None, None);
    harness.store().fail_deletes();
    let reply = call(
        harness.router(),
        delete(&oauth_uri("srv-plain"), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        harness.journal(),
        ["get_oauth:user-1:srv-plain", "delete:user-1:srv-plain"]
    );
    assert_eq!(harness.events_starting("tokens:"), 0);
}
