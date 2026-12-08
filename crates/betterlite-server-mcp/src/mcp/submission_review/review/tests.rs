#![cfg(test)]

use axum::http::StatusCode;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use rstest::rstest;

use super::super::pinning::PIN_PATH;
use super::super::submissions::{REGISTER_PATH, SUBMISSIONS_PATH};
use super::super::tests::support::{
    ACTIVE_ROW, ADMIN_KEY, Fixture, INTERNAL_KEY, NO_ROLE_KEY, PENDING_ROW, REGISTER_BODY,
    REJECTED_ROW, TEAM_KEY, VIEWER_KEY, admin, call, context, error_text, put, send, viewer,
};
use super::{APPROVE_PATH, REJECT_PATH};

const APPROVE_FORBIDDEN: &str = "Admin access required to approve MCP server submissions.";
const REJECT_FORBIDDEN: &str = "Admin access required to reject MCP server submissions.";
const NOT_FOUND: &str = "MCP server 'test-srv-1' not found.";
const ALREADY_ACTIVE: &str = "MCP server is already active.";
const ALREADY_REJECTED: &str = "MCP server is already rejected.";
const DATABASE_MESSAGE: &str = "Database not connected. Connect a database to your proxy";

const DRAFT_ROW: &str = r#"{"server_id":"test-srv-1","server_name":"test-server","transport":"sse","approval_status":"draft"}"#;
const NULL_STATUS_ROW: &str = r#"{"server_id":"test-srv-1","server_name":"test-server","transport":"sse","approval_status":null}"#;
const APPROVED_ROW: &str = r#"{"server_id":"test-srv-1","server_name":"test-server","transport":"sse","approval_status":"approved"}"#;

#[rstest]
#[case(ADMIN_KEY, StatusCode::NOT_FOUND)]
#[case(VIEWER_KEY, StatusCode::FORBIDDEN)]
#[case(INTERNAL_KEY, StatusCode::FORBIDDEN)]
#[case(NO_ROLE_KEY, StatusCode::FORBIDDEN)]
#[tokio::test]
async fn approve_admits_only_proxy_admins(#[case] key: &str, #[case] expected: StatusCode) {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&context(key)), "")).await;
    assert_eq!(reply.status(), expected);
    if expected == StatusCode::FORBIDDEN {
        assert_eq!(error_text(&reply), APPROVE_FORBIDDEN);
    } else {
        assert_eq!(error_text(&reply), NOT_FOUND);
    }
}

#[rstest]
#[case(ADMIN_KEY, StatusCode::NOT_FOUND)]
#[case(VIEWER_KEY, StatusCode::FORBIDDEN)]
#[case(INTERNAL_KEY, StatusCode::FORBIDDEN)]
#[case(NO_ROLE_KEY, StatusCode::FORBIDDEN)]
#[tokio::test]
async fn reject_admits_only_proxy_admins(#[case] key: &str, #[case] expected: StatusCode) {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        put(REJECT_PATH, Some(&context(key)), "{}"),
    )
    .await;
    assert_eq!(reply.status(), expected);
    if expected == StatusCode::FORBIDDEN {
        assert_eq!(error_text(&reply), REJECT_FORBIDDEN);
    } else {
        assert_eq!(error_text(&reply), NOT_FOUND);
    }
}

#[tokio::test]
async fn approve_sets_active_invalidates_the_submitter_and_reloads_in_order() {
    let fixture = Fixture::new();
    fixture.store().seed(PENDING_ROW);
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: McpServerTable = reply.json();
    assert_eq!(body.approval_status.as_deref(), Some("active"));
    assert_eq!(body.submitted_by.as_deref(), Some("submitter-1"));
    let credentials = body.credentials.as_ref().unwrap();
    assert!(credentials.client_secret.is_none());
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.get_mcp_server:test-srv-1"),
            String::from("store.approve_mcp_server:test-srv-1:test-admin"),
            String::from("cache.invalidate_submitted:submitter-1"),
            String::from("registry.reload"),
        ]
    );
}

#[tokio::test]
async fn approve_invalidates_with_a_null_submitter() {
    let fixture = Fixture::new();
    fixture.store().seed(NULL_STATUS_ROW);
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(
        fixture
            .journal()
            .contains(&String::from("cache.invalidate_submitted:none"))
    );
}

#[rstest]
#[case(PENDING_ROW)]
#[case(REJECTED_ROW)]
#[case(DRAFT_ROW)]
#[case(NULL_STATUS_ROW)]
#[case(APPROVED_ROW)]
#[tokio::test]
async fn approve_accepts_every_status_but_active(#[case] seeded_row: &str) {
    let fixture = Fixture::new();
    fixture.store().seed(seeded_row);
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: McpServerTable = reply.json();
    assert_eq!(body.approval_status.as_deref(), Some("active"));
}

#[tokio::test]
async fn approve_refuses_an_already_active_row() {
    let fixture = Fixture::new();
    fixture.store().seed(ACTIVE_ROW);
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_text(&reply), ALREADY_ACTIVE);
    assert!(
        !fixture
            .journal()
            .iter()
            .any(|entry| entry.starts_with("store.approve_mcp_server"))
    );
}

#[tokio::test]
async fn approve_answers_the_generic_500_when_the_read_fails() {
    let fixture = Fixture::new();
    fixture.store().fail_reads();
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().kind, "internal_server_error");
}

#[tokio::test]
async fn approve_answers_a_database_outage_with_no_db_connection() {
    let fixture = Fixture::new();
    fixture.store().fail_reads_with_outage();
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = reply.error();
    assert_eq!(body.message, TRANSIENT_MESSAGE);
    assert_eq!(body.kind, "no_db_connection");
    assert_eq!(body.param.as_deref(), Some("None"));
    assert_eq!(body.code.as_deref(), Some("503"));
}

#[tokio::test]
async fn approve_answers_a_write_outage_with_no_db_connection() {
    let fixture = Fixture::new();
    fixture.store().seed(PENDING_ROW);
    fixture.store().fail_approve_with_outage();
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.error().kind, "no_db_connection");
    assert!(!fixture.journal().contains(&String::from("registry.reload")));
}

#[tokio::test]
async fn approve_answers_the_generic_500_when_the_write_fails() {
    let fixture = Fixture::new();
    fixture.store().seed(PENDING_ROW);
    fixture.store().fail_approve();
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        !fixture
            .journal()
            .iter()
            .any(|entry| entry.starts_with("cache."))
    );
}

#[tokio::test]
async fn approve_answers_the_generic_500_when_the_reload_fails() {
    let fixture = Fixture::new();
    fixture.store().seed(PENDING_ROW);
    fixture.mutator().fail_reload();
    let reply = call(fixture.router(), put(APPROVE_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        fixture
            .journal()
            .contains(&String::from("cache.invalidate_submitted:submitter-1"))
    );
}

#[tokio::test]
async fn reject_stores_the_notes_and_skips_the_reload_for_a_pending_row() {
    let fixture = Fixture::new();
    fixture.store().seed(PENDING_ROW);
    let reply = call(
        fixture.router(),
        put(
            REJECT_PATH,
            Some(&admin()),
            r#"{"review_notes":"missing documentation"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: McpServerTable = reply.json();
    assert_eq!(body.approval_status.as_deref(), Some("rejected"));
    assert_eq!(body.review_notes.as_deref(), Some("missing documentation"));
    let credentials = body.credentials.as_ref().unwrap();
    assert!(credentials.client_secret.is_none());
    assert_eq!(
        credentials
            .upstream_resource
            .as_ref()
            .and_then(Option::as_ref)
            .map(String::as_str),
        Some("resource")
    );
    let calls = fixture.store().reject_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].server_id, "test-srv-1");
    assert_eq!(calls[0].touched_by, "test-admin");
    assert_eq!(
        calls[0].review_notes.as_deref(),
        Some("missing documentation")
    );
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.get_mcp_server:test-srv-1"),
            String::from("store.reject_mcp_server:test-srv-1:test-admin"),
        ]
    );
}

#[tokio::test]
async fn reject_reloads_only_a_previously_active_row() {
    let fixture = Fixture::new();
    fixture.store().seed(ACTIVE_ROW);
    let reply = call(fixture.router(), put(REJECT_PATH, Some(&admin()), "{}")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: McpServerTable = reply.json();
    assert_eq!(body.approval_status.as_deref(), Some("rejected"));
    assert!(fixture.store().reject_calls()[0].review_notes.is_none());
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.get_mcp_server:test-srv-1"),
            String::from("store.reject_mcp_server:test-srv-1:test-admin"),
            String::from("registry.reload"),
        ]
    );
}

#[rstest]
#[case("{}")]
#[case(r#"{"review_notes":null}"#)]
#[tokio::test]
async fn reject_keeps_null_notes_as_none(#[case] body: &str) {
    let fixture = Fixture::new();
    fixture.store().seed(PENDING_ROW);
    let reply = call(fixture.router(), put(REJECT_PATH, Some(&admin()), body)).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(fixture.store().reject_calls()[0].review_notes.is_none());
}

#[tokio::test]
async fn reject_refuses_an_already_rejected_row() {
    let fixture = Fixture::new();
    fixture.store().seed(REJECTED_ROW);
    let reply = call(fixture.router(), put(REJECT_PATH, Some(&admin()), "{}")).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_text(&reply), ALREADY_REJECTED);
}

#[tokio::test]
async fn reject_validates_the_body_before_the_role_check() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        put(REJECT_PATH, Some(&viewer()), r#"{"review_notes":5}"#),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "value_error");
    assert_eq!(
        issues[0].loc,
        vec![String::from("body"), String::from("review_notes")]
    );
    assert!(issues[0].msg.contains("expected a string"));
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn reject_requires_a_body() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), put(REJECT_PATH, Some(&viewer()), "")).await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].loc, vec![String::from("body")]);
    assert_eq!(issues[0].msg, "Field required");
}

#[tokio::test]
async fn reject_answers_the_generic_500_when_the_write_fails() {
    let fixture = Fixture::new();
    fixture.store().seed(PENDING_ROW);
    fixture.store().fail_reject();
    let reply = call(fixture.router(), put(REJECT_PATH, Some(&admin()), "{}")).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().message, "Internal server error");
}

#[tokio::test]
async fn approve_and_reject_refuse_a_non_admin_before_the_database_check() {
    let fixture = Fixture::new().without_database();
    let approved = call(fixture.router(), put(APPROVE_PATH, Some(&viewer()), "")).await;
    assert_eq!(approved.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_text(&approved), APPROVE_FORBIDDEN);
    let rejected = call(fixture.router(), put(REJECT_PATH, Some(&viewer()), "{}")).await;
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_text(&rejected), REJECT_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[rstest]
#[case("GET", SUBMISSIONS_PATH, ADMIN_KEY, "")]
#[case("POST", REGISTER_PATH, TEAM_KEY, REGISTER_BODY)]
#[case("POST", PIN_PATH, ADMIN_KEY, "")]
#[case("DELETE", PIN_PATH, ADMIN_KEY, "")]
#[case("PUT", APPROVE_PATH, ADMIN_KEY, "")]
#[case("PUT", REJECT_PATH, ADMIN_KEY, "{}")]
#[tokio::test]
async fn every_route_answers_the_database_text_before_any_lookup(
    #[case] method: &str,
    #[case] path: &str,
    #[case] key: &str,
    #[case] body: &str,
) {
    let fixture = Fixture::new().without_database();
    let reply = call(
        fixture.router(),
        send(method, path, Some(&context(key)), body),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_text(&reply), DATABASE_MESSAGE);
    assert!(fixture.journal().is_empty());
}
