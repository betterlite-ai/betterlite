#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_db::managed_resource_rows::mcp::McpStatus;

use super::super::tests::support::{
    ADMIN_KEY, FakeSources, Fixture, RESTRICTED_KEY, USER_KEY, admin, call, context, get_for, key,
    row,
};
use super::HealthRow;

fn ids(rows: &[HealthRow]) -> Vec<&str> {
    rows.iter().map(|row| row.server_id.as_str()).collect()
}

#[tokio::test]
async fn a_view_all_admin_lists_the_unfiltered_rows_and_hides_reachability() {
    let fixture = Fixture::new().view_all();
    fixture.health.with_unfiltered(vec![
        row(r#"{"server_id":"test-srv-1","transport":"http","status":"healthy"}"#),
        row(r#"{"server_id":"test-srv-2","transport":"http","status":"reachable"}"#),
    ]);
    let reply = call(
        fixture.router(),
        get_for(
            "/v1/mcp/server/health?server_ids=test-srv-1&server_ids=test-srv-2",
            &admin(),
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        fixture.health.unfiltered_calls(),
        [Some(vec![
            String::from("test-srv-1"),
            String::from("test-srv-2")
        ])]
    );
    let rows: Vec<HealthRow> = reply.json();
    assert_eq!(ids(&rows), ["test-srv-1", "test-srv-2"]);
    assert_eq!(rows[0].status, Some(McpStatus::Healthy));
    assert_eq!(rows[1].status, Some(McpStatus::Unknown));
}

#[tokio::test]
async fn include_reachability_keeps_the_reachable_status() {
    let fixture = Fixture::new().view_all();
    fixture.health.with_unfiltered(vec![row(
        r#"{"server_id":"test-srv-2","transport":"http","status":"reachable"}"#,
    )]);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/health?include_reachability=true", &admin()),
    )
    .await;
    let rows: Vec<HealthRow> = reply.json();
    assert_eq!(rows[0].status, Some(McpStatus::Reachable));
}

#[tokio::test]
async fn a_missing_status_stays_null() {
    let fixture = Fixture::new().view_all();
    fixture.health.with_unfiltered(vec![row(
        r#"{"server_id":"test-srv-1","transport":"http","status":null}"#,
    )]);
    let reply = call(fixture.router(), get_for("/v1/mcp/server/health", &admin())).await;
    assert_eq!(
        reply.text(),
        r#"[{"server_id":"test-srv-1","status":null}]"#
    );
}

#[tokio::test]
async fn a_restricted_key_reads_the_contexts_even_in_view_all() {
    let mut fixture = Fixture::new().view_all();
    fixture.sources = Arc::new(FakeSources::answering(vec![key(ADMIN_KEY)], Vec::new()));
    fixture.health.push_context(vec![row(
        r#"{"server_id":"test-srv-1","transport":"http","status":"healthy"}"#,
    )]);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/health", &context(RESTRICTED_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(fixture.health.unfiltered_calls().is_empty());
    let calls = fixture.health.context_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].user_id.as_deref(), Some("test-admin"));
    assert_eq!(calls[0].server_ids, None);
    assert!(calls[0].checked.is_empty());
    let rows: Vec<HealthRow> = reply.json();
    assert_eq!(ids(&rows), ["test-srv-1"]);
}

#[tokio::test]
async fn contexts_merge_first_seen_and_pass_the_checked_ids_on() {
    let mut fixture = Fixture::new();
    fixture.sources = Arc::new(FakeSources::answering(
        vec![key(ADMIN_KEY), key(USER_KEY)],
        Vec::new(),
    ));
    fixture.health.push_context(vec![
        row(r#"{"server_id":"test-srv-1","transport":"http","status":"healthy"}"#),
        row(r#"{"server_id":"test-srv-2","transport":"http","status":"reachable"}"#),
    ]);
    fixture.health.push_context(vec![
        row(r#"{"server_id":"test-srv-2","transport":"http","status":"healthy"}"#),
        row(r#"{"server_id":"test-srv-3","transport":"http","status":"unhealthy"}"#),
    ]);
    let reply = call(
        fixture.router(),
        get_for(
            "/v1/mcp/server/health?server_ids=test-srv-1&server_ids=test-srv-2",
            &context(USER_KEY),
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let rows: Vec<HealthRow> = reply.json();
    assert_eq!(ids(&rows), ["test-srv-1", "test-srv-2", "test-srv-3"]);
    assert_eq!(rows[1].status, Some(McpStatus::Unknown));
    let calls = fixture.health.context_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].user_id.as_deref(), Some("test-admin"));
    assert_eq!(calls[1].user_id.as_deref(), Some("test-user"));
    assert_eq!(
        calls[0].server_ids,
        Some(vec![String::from("test-srv-1"), String::from("test-srv-2")])
    );
    assert!(calls[0].checked.is_empty());
    assert_eq!(calls[1].checked, ["test-srv-1", "test-srv-2"]);
}

#[tokio::test]
async fn a_context_read_failure_is_the_internal_error_envelope() {
    let mut fixture = Fixture::new();
    fixture.sources = Arc::new(FakeSources::failing_contexts());
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/health", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let envelope = reply.error_envelope();
    assert_eq!(envelope.message, "Internal server error");
    assert_eq!(envelope.kind, "internal_server_error");
}

#[tokio::test]
async fn a_malformed_reachability_flag_is_a_validation_issue() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/health?include_reachability=maybe", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].loc, ["query", "include_reachability"]);
    assert_eq!(issues[0].msg, "not a boolean");
    assert_eq!(issues[0].kind, "bool_parsing");
}
