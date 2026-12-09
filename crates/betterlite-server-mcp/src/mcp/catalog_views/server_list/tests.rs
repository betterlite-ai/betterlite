#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;

use super::super::tests::support::{
    ADMIN_KEY, FakeSources, Fixture, NO_ROLE_KEY, RESTRICTED_ADMIN_KEY, RESTRICTED_KEY, SERVER_ONE,
    UI_KEY, USER_KEY, admin, call, context, get_for, key, row, team,
};

fn ids(rows: &[McpServerTable]) -> Vec<&str> {
    rows.iter().map(|row| row.server_id.as_str()).collect()
}

fn find<'rows>(rows: &'rows [McpServerTable], server_id: &str) -> &'rows McpServerTable {
    rows.iter()
        .find(|row| row.server_id == server_id)
        .expect("the server is in the response")
}

#[tokio::test]
async fn a_view_all_admin_reads_the_registry_tables_directly() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE).view_all();
    let reply = call(fixture.router(), get_for("/v1/mcp/server", &admin())).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(fixture.sources.contexts_asked(), 0);
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(ids(&rows), ["test-srv-1"]);
    assert!(rows[0].is_config.0);
    assert_eq!(rows[0].server_name.as_deref(), Some("test_weather"));
}

#[tokio::test]
async fn the_accessible_union_is_sorted_by_display_name() {
    let mut fixture = Fixture::new();
    fixture.sources = Arc::new(FakeSources::answering(
        vec![key(USER_KEY)],
        vec![vec![
            row(
                r#"{"server_id":"test-srv-2","transport":"http","server_name":"Alpha","url":"https://b.test"}"#,
            ),
            row(
                r#"{"server_id":"test-srv-1","transport":"http","server_name":"beta","url":"https://a.test"}"#,
            ),
        ]],
    ));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(ids(&rows), ["test-srv-2", "test-srv-1"]);
    assert!(rows[0].url.is_none());
}

#[tokio::test]
async fn an_admin_keeps_the_url_the_non_admin_view_strips() {
    let mut fixture = Fixture::new();
    fixture.sources = Arc::new(FakeSources::answering(
        vec![key(ADMIN_KEY)],
        vec![vec![row(
            r#"{"server_id":"test-srv-1","transport":"http","url":"https://a.test"}"#,
        )]],
    ));
    let reply = call(fixture.router(), get_for("/v1/mcp/server", &admin())).await;
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(rows[0].url.as_deref(), Some("https://a.test"));
}

#[tokio::test]
async fn a_restricted_key_gets_the_virtual_key_view() {
    let mut fixture = Fixture::new();
    fixture.sources = Arc::new(FakeSources::answering(
        vec![key(USER_KEY)],
        vec![vec![row(
            r#"{"server_id":"test-srv-1","transport":"http","allowed_tools":["a"],"mcp_access_groups":["g"],"url":"https://a.test"}"#,
        )]],
    ));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server", &context(RESTRICTED_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let rows: Vec<McpServerTable> = reply.json();
    assert!(rows[0].allowed_tools.is_empty());
    assert!(rows[0].mcp_access_groups.is_empty());
    assert!(rows[0].url.is_none());
}

#[tokio::test]
async fn a_restricted_admin_in_view_all_still_reads_the_sources() {
    let mut fixture = Fixture::new().with_config_server(SERVER_ONE).view_all();
    fixture.sources = Arc::new(FakeSources::answering(
        vec![key(RESTRICTED_ADMIN_KEY)],
        vec![vec![row(
            r#"{"server_id":"test-srv-2","transport":"http","server_name":"restricted_view"}"#,
        )]],
    ));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server", &context(RESTRICTED_ADMIN_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(fixture.sources.contexts_asked(), 1);
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(ids(&rows), ["test-srv-2"]);
}

#[tokio::test]
async fn a_restricted_key_cannot_query_a_team() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server?team_id=team-1", &context(RESTRICTED_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.text_detail(),
        "Restricted virtual keys cannot query team-scoped MCP servers."
    );
    assert!(fixture.teams.team_calls().is_empty());
}

#[tokio::test]
async fn a_user_outside_the_team_is_refused() {
    let fixture = Fixture::new();
    fixture
        .teams
        .with_team(team("team-1", &[("other-user", "user")]));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server?team_id=team-1", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.text_detail(),
        "You do not have permission to view MCP servers for this team."
    );
    assert_eq!(fixture.teams.team_calls(), ["team-1"]);
}

#[tokio::test]
async fn a_team_member_reads_the_team_servers_after_two_lookups() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE);
    fixture
        .teams
        .with_team(team("team-1", &[("test-user", "admin")]));
    fixture.teams.with_allowed(&["test-srv-1"]);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server?team_id=team-1", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(ids(&rows), ["test-srv-1"]);
    assert_eq!(fixture.teams.team_calls(), ["team-1", "team-1"]);
    assert_eq!(fixture.teams.allowed_calls(), 1);
}

#[tokio::test]
async fn an_admin_team_read_unions_the_allow_all_keys_servers() {
    let fixture = Fixture::new()
        .with_config_server(SERVER_ONE)
        .with_config_server(
            r#"{"server_id":"all-keys","name":"n","server_name":"allow_all","transport":"http","allow_all_keys":true}"#,
        );
    fixture.teams.with_team(team("team-1", &[]));
    fixture.teams.with_allowed(&["test-srv-1"]);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server?team_id=team-1", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(ids(&rows), ["all-keys", "test-srv-1"]);
    assert_eq!(fixture.teams.team_calls(), ["team-1"]);
    assert_eq!(fixture.teams.allowed_calls(), 1);
}

#[tokio::test]
async fn an_unknown_team_is_the_team_not_found_body() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server?team_id=missing", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.object_error(),
        "Team doesn't exist in db. Team=missing. Create team via `/team/new` call."
    );
}

#[tokio::test]
async fn a_blank_team_id_reads_the_accessible_view_instead() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE).view_all();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server?team_id=%20", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(ids(&rows), ["test-srv-1"]);
    assert!(fixture.teams.team_calls().is_empty());
}

#[tokio::test]
async fn the_connected_app_view_marks_reachability_only_for_a_ui_session() {
    let fixture = Fixture::new()
        .with_config_server(SERVER_ONE)
        .with_config_server(
            r#"{"server_id":"test-srv-2","name":"n","server_name":"second","transport":"http"}"#,
        )
        .view_all();
    fixture.connections.with_reachable(&["test-srv-1"]);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server?connected_app_view=true", &context(UI_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(
        find(&rows, "test-srv-1").connected_app_reachable,
        Some(true)
    );
    assert_eq!(
        find(&rows, "test-srv-2").connected_app_reachable,
        Some(false)
    );
    assert_eq!(fixture.connections.calls(), ["test-user"]);

    let plain = Fixture::new().with_config_server(SERVER_ONE).view_all();
    let plain_reply = call(
        plain.router(),
        get_for("/v1/mcp/server?connected_app_view=true", &admin()),
    )
    .await;
    let plain_rows: Vec<McpServerTable> = plain_reply.json();
    assert_eq!(plain_rows[0].connected_app_reachable, None);
    assert!(plain.connections.calls().is_empty());
}

#[tokio::test]
async fn a_byok_row_is_annotated_with_one_batched_credential_read() {
    let mut fixture = Fixture::new();
    fixture.sources = Arc::new(FakeSources::answering(
        vec![key(USER_KEY)],
        vec![vec![row(
            r#"{"server_id":"test-srv-1","transport":"http","is_byok":true}"#,
        )]],
    ));
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    database.answering_credentials(&["test-srv-1"]);
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        database.credential_calls(),
        [(String::from("test-user"), vec![String::from("test-srv-1")])]
    );
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(rows[0].has_user_credential, Some(true));
}

#[tokio::test]
async fn a_key_without_a_user_id_makes_no_credential_read() {
    let mut fixture = Fixture::new();
    fixture.sources = Arc::new(FakeSources::answering(
        vec![key(NO_ROLE_KEY)],
        vec![vec![row(
            r#"{"server_id":"test-srv-1","transport":"http","is_byok":true}"#,
        )]],
    ));
    let database = Arc::clone(
        fixture
            .database
            .as_ref()
            .expect("the fixture has a database"),
    );
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server", &context(NO_ROLE_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(database.credential_calls().is_empty());
    let rows: Vec<McpServerTable> = reply.json();
    assert_eq!(rows[0].has_user_credential, None);
}

#[tokio::test]
async fn a_failed_source_read_is_the_internal_error_envelope() {
    let mut fixture = Fixture::new();
    fixture.sources = Arc::new(FakeSources::failing_tables(vec![key(USER_KEY)]));
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server", &context(USER_KEY)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error_envelope().message, "Internal server error");
}

#[tokio::test]
async fn a_malformed_connected_app_flag_is_a_validation_issue() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server?connected_app_view=maybe", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].loc, ["query", "connected_app_view"]);
    assert_eq!(issues[0].kind, "bool_parsing");
}
