#![cfg(test)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_db::managed_resource_rows::mcp::{McpServerTable, McpStatus};

use super::super::tests::support::{
    CLOCK_TEXT, FakeAccess, Fixture, SERVER_ONE, USER_KEY, admin, call, context, get_for, row,
    with_peer,
};

const FORBIDDEN_DETAIL: &str = "User does not have permission to view mcp server with id test-srv-1. You can only view mcp servers that you have access to.";
const PRIVATE_SERVER: &str = r#"{"server_id":"test-srv-1","name":"test_weather","transport":"http","server_name":"test_weather","available_on_public_internet":false}"#;

fn fixture_with_row(row_json: &str) -> Fixture {
    let fixture = Fixture::new();
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.answering_server(Some(row(row_json)));
    fixture
}

#[tokio::test]
async fn an_admin_reads_the_database_row_and_checks_its_health() {
    let fixture = fixture_with_row(
        r#"{"server_id":"test-srv-1","transport":"http","server_name":"test_weather"}"#,
    );
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let server: McpServerTable = reply.json();
    assert_eq!(server.server_id, "test-srv-1");
    assert_eq!(server.server_name.as_deref(), Some("test_weather"));
    assert_eq!(server.status, Some(McpStatus::Unknown));
    assert_eq!(fixture.health.checked(), ["test-srv-1"]);
    let added = fixture.health.added();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].server_id, "test-srv-1");
}

#[tokio::test]
async fn include_reachability_maps_the_checked_status() {
    let fixture = fixture_with_row(r#"{"server_id":"test-srv-1","transport":"http"}"#);
    fixture.health.answer_check(row(
        r#"{"server_id":"test-srv-1","transport":"http","status":"reachable"}"#,
    ));
    let replied = call(
        fixture.router(),
        get_for(
            "/v1/mcp/server/test-srv-1?include_reachability=true",
            &admin(),
        ),
    )
    .await;
    let server: McpServerTable = replied.json();
    assert_eq!(server.status, Some(McpStatus::Reachable));

    let hidden = fixture_with_row(r#"{"server_id":"test-srv-1","transport":"http"}"#);
    hidden.health.answer_check(row(
        r#"{"server_id":"test-srv-1","transport":"http","status":"reachable"}"#,
    ));
    let reply = call(
        hidden.router(),
        get_for("/v1/mcp/server/test-srv-1", &admin()),
    )
    .await;
    let hidden_server: McpServerTable = reply.json();
    assert_eq!(hidden_server.status, Some(McpStatus::Unknown));
}

#[tokio::test]
async fn a_health_failure_falls_back_to_the_clock_time_and_the_error() {
    let fixture = fixture_with_row(r#"{"server_id":"test-srv-1","transport":"http"}"#);
    fixture.health.fail_check("the health check failed");
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let server: McpServerTable = reply.json();
    assert_eq!(server.status, Some(McpStatus::Unknown));
    assert_eq!(
        server.health_check_error.as_deref(),
        Some("the health check failed")
    );
    assert!(reply.text().contains(CLOCK_TEXT));
}

#[tokio::test]
async fn a_non_admin_without_access_is_forbidden() {
    let fixture = fixture_with_row(r#"{"server_id":"test-srv-1","transport":"http"}"#);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.object_error(), FORBIDDEN_DETAIL);
    assert_eq!(fixture.access.asked(), ["test-srv-1"]);
}

#[tokio::test]
async fn a_non_admin_with_access_reads_the_sanitized_row() {
    let mut fixture = fixture_with_row(
        r#"{"server_id":"test-srv-1","transport":"http","spec_path":"/spec.json"}"#,
    );
    fixture.access = Arc::new(FakeAccess::allowing(true));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let server: McpServerTable = reply.json();
    assert_eq!(server.server_id, "test-srv-1");
    assert!(server.spec_path.is_none());
}

#[tokio::test]
async fn a_pending_row_in_view_all_still_runs_the_access_check() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE).view_all();
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.answering_server(Some(row(
        r#"{"server_id":"test-srv-1","transport":"http","approval_status":"pending"}"#,
    )));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.object_error(), FORBIDDEN_DETAIL);
    assert_eq!(fixture.access.asked(), ["test-srv-1"]);
}

#[tokio::test]
async fn an_active_row_outside_view_all_still_runs_the_access_check() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE);
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.answering_server(Some(row(
        r#"{"server_id":"test-srv-1","transport":"http"}"#,
    )));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.object_error(), FORBIDDEN_DETAIL);
    assert_eq!(fixture.access.asked(), ["test-srv-1"]);
}

#[tokio::test]
async fn an_active_row_known_to_the_registry_is_a_catalog_view() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE).view_all();
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.answering_server(Some(row(
        r#"{"server_id":"test-srv-1","transport":"http"}"#,
    )));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(fixture.access.asked().is_empty());
    assert_eq!(fixture.health.added().len(), 1);
}

#[tokio::test]
async fn a_registry_only_server_is_not_written_back() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let server: McpServerTable = reply.json();
    assert_eq!(server.server_id, "test-srv-1");
    assert!(fixture.health.added().is_empty());
    assert_eq!(fixture.health.checked(), ["test-srv-1"]);
}

#[tokio::test]
async fn a_name_resolves_through_the_registry_and_checks_the_requested_name() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test_weather", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let server: McpServerTable = reply.json();
    assert_eq!(server.server_id, "test-srv-1");
    assert_eq!(fixture.health.checked(), ["test_weather"]);
}

#[tokio::test]
async fn a_private_server_resolves_by_id_from_an_internal_peer() {
    let fixture = Fixture::new().with_config_server(PRIVATE_SERVER);
    let address = SocketAddr::from(([10_u8, 0_u8, 0_u8, 7_u8], 4000_u16));
    let request = with_peer(get_for("/v1/mcp/server/test-srv-1", &admin()), address);
    let reply = call(fixture.router(), request).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let server: McpServerTable = reply.json();
    assert_eq!(server.server_id, "test-srv-1");
}

#[tokio::test]
async fn an_unknown_server_is_not_found_for_an_admin_and_a_user_alike() {
    let fixture = Fixture::new();
    let admin_reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/missing", &admin()),
    )
    .await;
    assert_eq!(admin_reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        admin_reply.object_error(),
        "MCP Server with id missing not found"
    );

    let user_reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/missing", &context(USER_KEY)),
    )
    .await;
    assert_eq!(user_reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        user_reply.object_error(),
        "MCP Server with id missing not found"
    );
}

#[tokio::test]
async fn a_database_lookup_failure_is_the_internal_error_envelope() {
    let fixture = Fixture::new();
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.failing_server();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error_envelope().message, "Internal server error");
}

#[tokio::test]
async fn a_malformed_reachability_flag_is_a_validation_issue_before_the_database_check() {
    let fixture = Fixture::new().without_database();
    let reply = call(
        fixture.router(),
        get_for(
            "/v1/mcp/server/test-srv-1?include_reachability=maybe",
            &admin(),
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].loc, ["query", "include_reachability"]);
    assert_eq!(issues[0].kind, "bool_parsing");
}
