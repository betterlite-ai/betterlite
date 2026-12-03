#![cfg(test)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_mcp::tools::schemas::McpTool;

use super::super::tests::support::{
    Fixture, admin, call, get_anonymous, get_for, row, with_header, with_peer,
};
use super::{AccessGroupsResponse, ClientIpResponse, ToolsResponse};

fn tool(json: &str) -> McpTool {
    serde_json::from_str(json).expect("the tool fixture parses")
}

#[tokio::test]
async fn tools_returns_the_listing_with_aliased_fields_and_null_kept() {
    let fixture = Fixture::new();
    fixture.tools.answering(vec![tool(
        r#"{"name":"test_tool","description":null,"inputSchema":{"type":"object"}}"#,
    )]);
    let reply = call(fixture.router(), get_for("/v1/mcp/tools", &admin())).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(fixture.tools.calls(), [Some(String::from("test-admin"))]);
    let response: ToolsResponse = reply.json();
    assert_eq!(response.tools.len(), 1);
    assert_eq!(response.tools[0].name, "test_tool");
    assert!(response.tools[0].description.is_none());
    assert!(response.tools[0].input_schema.is_some());
    assert!(reply.text().contains("\"inputSchema\""));
    assert!(reply.text().contains("\"description\":null"));
}

#[tokio::test]
async fn a_tool_listing_failure_answers_the_internal_error_envelope() {
    let fixture = Fixture::new();
    fixture.tools.failing("the upstream listing failed");
    let reply = call(fixture.router(), get_for("/v1/mcp/tools", &admin())).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let envelope = reply.error_envelope();
    assert_eq!(envelope.message, "Internal server error");
    assert_eq!(envelope.kind, "internal_server_error");
}

#[tokio::test]
async fn access_groups_unions_config_and_table_groups_sorted_and_deduplicated() {
    let fixture = Fixture::new().with_config_server(
        r#"{"server_id":"test-srv-1","name":"test_weather","transport":"http","access_groups":["zeta","alpha"]}"#,
    );
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.answering_tables(vec![row(
        r#"{"server_id":"test-srv-2","transport":"http","mcp_access_groups":["beta","alpha"]}"#,
    )]);
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/access_groups")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let response: AccessGroupsResponse = reply.json();
    assert_eq!(response.access_groups, ["alpha", "beta", "zeta"]);
}

#[tokio::test]
async fn access_groups_keeps_the_config_groups_when_the_table_read_fails() {
    let fixture = Fixture::new().with_config_server(
        r#"{"server_id":"test-srv-1","name":"test_weather","transport":"http","access_groups":["test-group"]}"#,
    );
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.failing_tables();
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/access_groups")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let response: AccessGroupsResponse = reply.json();
    assert_eq!(response.access_groups, ["test-group"]);
}

#[tokio::test]
async fn access_groups_skips_empty_group_lists() {
    let fixture = Fixture::new().with_config_server(
        r#"{"server_id":"test-srv-1","name":"test_weather","transport":"http","access_groups":[]}"#,
    );
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.answering_tables(vec![row(
        r#"{"server_id":"test-srv-2","transport":"http","mcp_access_groups":[]}"#,
    )]);
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/access_groups")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let response: AccessGroupsResponse = reply.json();
    assert!(response.access_groups.is_empty());
}

#[tokio::test]
async fn access_groups_without_a_database_reads_the_config_groups() {
    let fixture = Fixture::new()
        .with_config_server(
            r#"{"server_id":"test-srv-1","name":"test_weather","transport":"http","access_groups":["test-group"]}"#,
        )
        .without_database();
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/access_groups")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let response: AccessGroupsResponse = reply.json();
    assert_eq!(response.access_groups, ["test-group"]);
}

#[tokio::test]
async fn client_ip_reads_the_direct_peer() {
    let fixture = Fixture::new();
    let address = SocketAddr::from(([10_u8, 0_u8, 0_u8, 7_u8], 4321_u16));
    let request = with_peer(get_for("/v1/mcp/network/client-ip", &admin()), address);
    let reply = call(fixture.router(), request).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let response: ClientIpResponse = reply.json();
    assert_eq!(response.ip.as_deref(), Some("10.0.0.7"));
}

#[tokio::test]
async fn client_ip_is_null_when_no_peer_and_the_forwarded_chain_is_untrusted() {
    let mut fixture = Fixture::new();
    fixture.network.use_x_forwarded_for = true;
    fixture.network.mcp_trusted_proxy_ranges = Some(vec![String::from("10.0.0.0/8")]);
    let request = with_header(
        get_for("/v1/mcp/network/client-ip", &admin()),
        "x-forwarded-for",
        "203.0.113.9",
    );
    let reply = call(fixture.router(), request).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let response: ClientIpResponse = reply.json();
    assert_eq!(response.ip, None);
}

#[tokio::test]
async fn client_ip_without_a_peer_is_the_empty_address() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/network/client-ip", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let response: ClientIpResponse = reply.json();
    assert_eq!(response.ip.as_deref(), Some(""));
}
