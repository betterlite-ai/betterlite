#![cfg(test)]

use axum::http::StatusCode;

use super::super::tests::support::{
    ConnectorReply, CreateBehavior, Fixture, IMPORT_PATH, admin, call, capture, post, viewer,
};
use super::super::{DATABASE_MESSAGE, IMPORT_FORBIDDEN};

const TWO_CONNECTORS: &str = r#"{"mcp_servers":{"Test Weather":{"url":"https://mcp.example.test/sse"},"Other Connector":{"url":"https://mcp.example.test/http"}}}"#;
const CAMEL_CONNECTORS: &str =
    r#"{"mcpServers":{"Camel Connector":{"url":"https://mcp.example.test/sse"}}}"#;
const EXISTING_ROW: &str = r#"{"server_id":"test-existing","server_name":"test_weather","alias":"test_weather","transport":"sse"}"#;
const DUPLICATE_LIST: &str = r#"{"mcp_servers":[{"name":"Test Weather","url":"https://mcp.example.test/sse"},{"name":"Test Weather","url":"https://mcp.example.test/http"}]}"#;
const MISSING_NAME_LIST: &str = r#"{"mcp_servers":[{"url":"https://mcp.example.test/sse"},{"name":"Other Connector","url":"https://mcp.example.test/http"}]}"#;
const EXISTING_THEN_GOOD: &str = r#"{"mcp_servers":[{"name":"Test Weather","url":"https://mcp.example.test/sse"},{"name":"Fresh Connector","url":"https://mcp.example.test/http"}]}"#;
const EMPTY_LIST: &str = r#"{"mcp_servers":[]}"#;

#[tokio::test]
async fn import_creates_every_entry_in_input_order() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), TWO_CONNECTORS),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: ConnectorReply = reply.json();
    assert_eq!(body.imported.len(), 2);
    assert_eq!(body.imported[0].name, "Test Weather");
    assert_eq!(body.imported[0].alias, "Test_Weather");
    assert_eq!(body.imported[0].server_id, "test-srv-1");
    assert_eq!(body.imported[1].name, "Other Connector");
    assert!(body.skipped.is_empty());
    assert!(body.errors.is_empty());
    let text = reply.text();
    let imported_at = text.find("\"imported\"").unwrap();
    let skipped_at = text.find("\"skipped\"").unwrap();
    let errors_at = text.find("\"errors\"").unwrap();
    assert!(imported_at < skipped_at && skipped_at < errors_at);
}

#[tokio::test]
async fn import_runs_the_store_and_one_reload() {
    let fixture = Fixture::new();
    call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), TWO_CONNECTORS),
    )
    .await;
    assert_eq!(
        fixture.journal(),
        vec![
            "store.get_all_servers",
            "store.create:",
            "registry.add:test-srv-1",
            "store.create:",
            "registry.add:test-srv-1",
            "registry.reload",
        ]
    );
}

#[tokio::test]
async fn import_accepts_the_camel_case_key() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), CAMEL_CONNECTORS),
    )
    .await;
    let body: ConnectorReply = reply.json();
    assert_eq!(body.imported[0].name, "Camel Connector");
    assert_eq!(body.imported[0].alias, "Camel_Connector");
}

#[tokio::test]
async fn import_checks_the_database_before_the_gate() {
    let fixture = Fixture::new().without_database();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&viewer()), TWO_CONNECTORS),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(&reply.detail()["error"], DATABASE_MESSAGE);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn import_refuses_a_view_only_admin_before_converting() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&viewer()), MISSING_NAME_LIST),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(&reply.detail()["error"], IMPORT_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn import_refuses_a_request_without_a_key() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), post(IMPORT_PATH, None, TWO_CONNECTORS)).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(&reply.detail()["error"], IMPORT_FORBIDDEN);
}

#[tokio::test]
async fn import_skips_a_name_that_already_exists() {
    let fixture = Fixture::new();
    fixture.store().seed(EXISTING_ROW);
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), EXISTING_THEN_GOOD),
    )
    .await;
    let body: ConnectorReply = reply.json();
    assert_eq!(body.skipped.len(), 1);
    assert_eq!(body.skipped[0].name, "Test Weather");
    assert_eq!(
        body.skipped[0].reason,
        "An MCP server named 'Test_Weather' already exists."
    );
    assert_eq!(body.imported.len(), 1);
    assert_eq!(body.imported[0].name, "Fresh Connector");
}

#[tokio::test]
async fn import_reports_an_existing_name_for_every_copy() {
    let fixture = Fixture::new();
    fixture.store().seed(EXISTING_ROW);
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), DUPLICATE_LIST),
    )
    .await;
    let body: ConnectorReply = reply.json();
    assert_eq!(body.skipped.len(), 2);
    assert_eq!(
        body.skipped[0].reason,
        "An MCP server named 'Test_Weather' already exists."
    );
    assert_eq!(
        body.skipped[1].reason,
        "An MCP server named 'Test_Weather' already exists."
    );
    assert!(body.imported.is_empty());
    assert!(!fixture.journal().contains(&String::from("registry.reload")));
}

#[tokio::test]
async fn import_skips_the_second_of_two_new_duplicates() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), DUPLICATE_LIST),
    )
    .await;
    let body: ConnectorReply = reply.json();
    assert_eq!(body.imported.len(), 1);
    assert_eq!(body.skipped.len(), 1);
    assert_eq!(
        body.skipped[0].reason,
        "Duplicate connector name 'Test_Weather' in the import payload."
    );
    assert_eq!(fixture.store().created().len(), 1);
}

#[tokio::test]
async fn import_reports_a_conversion_failure_and_keeps_the_rest() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), MISSING_NAME_LIST),
    )
    .await;
    let body: ConnectorReply = reply.json();
    assert_eq!(body.errors.len(), 1);
    assert_eq!(body.errors[0].name, "https://mcp.example.test/sse");
    assert_eq!(
        body.errors[0].error,
        "Connector entries in list form must have a name."
    );
    assert_eq!(body.imported.len(), 1);
    assert_eq!(body.imported[0].name, "Other Connector");
}

#[tokio::test]
async fn import_reports_a_name_the_rules_refuse() {
    let fixture = Fixture::new();
    let name = "a".repeat(130);
    let body =
        format!(r#"{{"mcp_servers":[{{"name":"{name}","url":"https://mcp.example.test/sse"}}]}}"#);
    let reply = call(fixture.router(), post(IMPORT_PATH, Some(&admin()), &body)).await;
    let parsed: ConnectorReply = reply.json();
    assert_eq!(parsed.errors.len(), 1);
    assert!(
        parsed.errors[0]
            .error
            .starts_with("Invalid MCP tool prefix")
    );
    assert!(fixture.store().created().is_empty());
}

#[tokio::test]
async fn import_skips_a_store_conflict() {
    let fixture = Fixture::new();
    fixture.store().create_with(CreateBehavior::Conflict);
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), TWO_CONNECTORS),
    )
    .await;
    let body: ConnectorReply = reply.json();
    assert_eq!(body.skipped.len(), 2);
    assert_eq!(
        body.skipped[0].reason,
        "An MCP server with alias 'Test_Weather' already exists (server_id=test-existing). MCP server names and aliases must be unique, case-insensitive."
    );
    assert!(body.imported.is_empty());
    assert!(!fixture.journal().contains(&String::from("registry.reload")));
}

#[tokio::test]
async fn import_reports_a_store_error_and_logs_it() {
    let fixture = Fixture::new();
    fixture.store().create_with(CreateBehavior::Fails);
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), CAMEL_CONNECTORS),
    )
    .await;
    let body: ConnectorReply = reply.json();
    assert_eq!(body.errors.len(), 1);
    assert_eq!(body.errors[0].name, "Camel Connector");
    assert_eq!(
        body.errors[0].error,
        "the MCP server update has no server_id"
    );
    assert!(captured.text().contains(
        "Error importing mcp server Camel Connector: the MCP server update has no server_id"
    ));
}

#[tokio::test]
async fn import_keeps_the_entry_when_the_registry_registration_fails() {
    let fixture = Fixture::new();
    fixture.mutator().fail_add();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), CAMEL_CONNECTORS),
    )
    .await;
    let body: ConnectorReply = reply.json();
    assert_eq!(body.imported.len(), 1);
    assert!(fixture.journal().contains(&String::from("registry.reload")));
    assert!(captured.text().contains(
        "Imported mcp server Camel Connector committed but in-memory registration failed"
    ));
}

#[tokio::test]
async fn import_reload_failure_does_not_change_the_response() {
    let fixture = Fixture::new();
    fixture.mutator().fail_reload();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), CAMEL_CONNECTORS),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: ConnectorReply = reply.json();
    assert_eq!(body.imported.len(), 1);
    assert!(
        captured
            .text()
            .contains("MCP connector import committed but registry refresh failed")
    );
}

#[tokio::test]
async fn import_does_not_reload_when_nothing_was_written() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), EMPTY_LIST),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(fixture.journal(), vec!["store.get_all_servers"]);
}

#[tokio::test]
async fn import_fails_with_a_generic_500_when_the_list_cannot_be_read() {
    let fixture = Fixture::new();
    fixture.store().fail_listing();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), TWO_CONNECTORS),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().message, "Internal server error");
}

#[tokio::test]
async fn import_stores_the_caller_as_touched_by() {
    let fixture = Fixture::new();
    call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), CAMEL_CONNECTORS),
    )
    .await;
    assert_eq!(fixture.store().created()[0].touched_by, "test-admin");
}

#[tokio::test]
async fn import_rejects_a_body_without_connectors() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), post(IMPORT_PATH, Some(&admin()), "{}")).await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].loc, vec!["body", "mcp_servers"]);
    assert_eq!(issues[0].msg, "Field required");
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn import_rejects_a_connector_list_of_the_wrong_type() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), r#"{"mcp_servers":5}"#),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "value_error");
    assert_eq!(issues[0].loc, vec!["body", "mcp_servers"]);
}
