#![cfg(test)]

use axum::http::StatusCode;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::server_record::OAuth2Flow;
use rstest::rstest;

use super::super::tests::support::{
    CREATE_BODY, CREATE_PATH, CreateBehavior, Fixture, NO_USER_KEY, SERVER_ONE, admin, call,
    capture, context, post, viewer,
};
use super::super::{CREATE_FORBIDDEN, DATABASE_MESSAGE};

const INVALID_NAME_BODY: &str =
    r#"{"server_name":"bad:name","url":"https://mcp.example.test/sse","transport":"sse"}"#;
const RESERVED_BODY: &str = r#"{"server_id":"all-team-mcpservers","server_name":"reserved","url":"https://mcp.example.test/sse","transport":"sse"}"#;
const OAUTH_BODY: &str = r#"{"server_name":"oauth-server","transport":"http","url":"https://mcp.example.test/mcp","auth_type":"oauth2","token_url":"https://mcp.example.test/token","credentials":{"client_id":"client-id","client_secret":"client-secret"}}"#;
const SUBMITTED_BODY: &str = r#"{"server_name":"submitted","url":"https://mcp.example.test/sse","transport":"sse","approval_status":"pending_review","submitted_by":"test-user","submitted_at":"2026-01-01T00:00:00Z"}"#;
const HTTP_WITHOUT_URL_BODY: &str = r#"{"transport":"http"}"#;
const ID_JAG_BODY: &str = r#"{"server_id":"test-srv-1","server_name":"id-jag","url":"https://mcp.example.test/sse","transport":"sse","auth_type":"oauth2_id_jag"}"#;

#[tokio::test]
async fn create_answers_201_with_the_redacted_row() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    let row: McpServerTable = reply.json();
    assert_eq!(row.server_id, "test-srv-1");
    assert_eq!(row.alias.as_deref(), Some("test-weather"));
    assert_eq!(row.approval_status.as_deref(), Some("active"));
    assert!(row.mcp_info.is_some());
    assert_eq!(
        fixture.journal(),
        vec![
            "store.get_server:test-srv-1",
            "store.create:test-srv-1",
            "registry.add:test-srv-1",
            "registry.reload",
            "public.get",
        ]
    );
}

#[tokio::test]
async fn create_checks_the_database_before_validation() {
    let fixture = Fixture::new().without_database();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&viewer()), INVALID_NAME_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail().get("error").unwrap(), DATABASE_MESSAGE);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn create_validates_the_name_before_the_admin_gate() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&viewer()), INVALID_NAME_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "Server name cannot contain ':'. Use an alternative character instead Found: bad:name"
    );
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn create_refuses_a_view_only_admin() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&viewer()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail().get("error").unwrap(), CREATE_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn create_refuses_a_request_without_a_key() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), post(CREATE_PATH, None, CREATE_BODY)).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail().get("error").unwrap(), CREATE_FORBIDDEN);
}

#[rstest]
#[case::team("all-team-mcpservers")]
#[case::proxy("all-proxy-mcpservers")]
#[tokio::test]
async fn create_rejects_a_reserved_id_without_a_store_read(#[case] reserved: &str) {
    let body = RESERVED_BODY.replace("all-team-mcpservers", reserved);
    let fixture = Fixture::new();
    let reply = call(fixture.router(), post(CREATE_PATH, Some(&admin()), &body)).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        &format!("MCP Server with id {reserved} is special and cannot be used.")
    );
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn create_gates_before_the_reserved_id_check() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&viewer()), RESERVED_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail().get("error").unwrap(), CREATE_FORBIDDEN);
}

#[tokio::test]
async fn create_rejects_an_existing_database_row() {
    let fixture = Fixture::new();
    fixture.store().seed(SERVER_ONE);
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "MCP Server with id test-srv-1 already exists. Cannot create another."
    );
    assert_eq!(fixture.journal(), vec!["store.get_server:test-srv-1"]);
}

#[tokio::test]
async fn create_rejects_a_config_declared_server() {
    let fixture = Fixture::new().with_config_server(
        r#"{"server_id":"test-srv-1","name":"config-weather","transport":"sse"}"#,
    );
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "MCP Server with id test-srv-1 already exists. Cannot create another."
    );
}

#[tokio::test]
async fn create_lookup_failure_is_a_generic_500() {
    let fixture = Fixture::new();
    fixture.store().fail_reads();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().message, "Internal server error");
    assert_eq!(reply.error().kind, "internal_server_error");
}

#[tokio::test]
async fn create_conflict_from_the_store_is_400() {
    let fixture = Fixture::new();
    fixture.store().create_with(CreateBehavior::Conflict);
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "An MCP server with alias 'test-weather' already exists (server_id=test-existing). MCP server names and aliases must be unique, case-insensitive."
    );
    assert_eq!(
        fixture.journal(),
        vec!["store.get_server:test-srv-1", "store.create:test-srv-1"]
    );
}

#[tokio::test]
async fn create_store_error_is_500_and_logged() {
    let fixture = Fixture::new();
    fixture.store().create_with(CreateBehavior::Fails);
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    let expected = "Error creating mcp server: the MCP server update has no server_id";
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail().get("error").unwrap(), expected);
    assert!(captured.text().contains(expected));
}

#[tokio::test]
async fn create_registry_add_failure_still_answers_201() {
    let fixture = Fixture::new();
    fixture.mutator().fail_add();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert!(!fixture.journal().contains(&String::from("registry.reload")));
    assert!(captured.text().contains(
        "MCP server test-srv-1 created but in-memory registry refresh failed: the stored MCP server row has no server_id"
    ));
}

#[tokio::test]
async fn create_registry_reload_failure_still_answers_201() {
    let fixture = Fixture::new();
    fixture.mutator().fail_reload();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert!(fixture.journal().contains(&String::from("registry.reload")));
    assert!(captured.text().contains(
        "MCP server test-srv-1 created but in-memory registry refresh failed: the stored MCP server row has no server_id"
    ));
}

#[tokio::test]
async fn create_stamps_an_omitted_oauth2_flow() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), OAUTH_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    let calls = fixture.store().created();
    assert_eq!(
        calls[0].payload.oauth2_flow,
        Some(OAuth2Flow::ClientCredentials)
    );
}

#[tokio::test]
async fn create_forces_active_and_clears_the_submission_fields() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), SUBMITTED_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    let calls = fixture.store().created();
    let payload = &calls[0].payload;
    assert_eq!(payload.approval_status.as_deref(), Some("active"));
    assert!(payload.submitted_by.is_none());
    assert!(payload.submitted_at.is_none());
}

#[tokio::test]
async fn create_warns_when_an_id_jag_server_outruns_sso() {
    let fixture = Fixture::new();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), ID_JAG_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert!(captured.text().contains(
        "MCP server test-srv-1 is registered with auth_type=oauth2_id_jag, but no SSO provider is configured"
    ));
}

#[tokio::test]
async fn create_stores_the_caller_as_touched_by() {
    let fixture = Fixture::new();
    call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(fixture.store().created()[0].touched_by, "test-admin");
}

#[tokio::test]
async fn create_falls_back_to_the_default_admin_name() {
    let fixture = Fixture::new();
    let caller = context(NO_USER_KEY);
    call(
        fixture.router(),
        post(CREATE_PATH, Some(&caller), CREATE_BODY),
    )
    .await;
    assert_eq!(fixture.store().created()[0].touched_by, "default_user_id");
}

#[tokio::test]
async fn create_rejects_a_body_with_no_remote_address() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), HTTP_WITHOUT_URL_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "value_error");
    assert_eq!(issues[0].loc, vec!["body"]);
    assert_eq!(
        issues[0].msg,
        "Value error, url or spec_path is required for HTTP/SSE transport"
    );
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn create_rejects_a_body_that_is_not_json() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), post(CREATE_PATH, None, "{not json")).await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.issues()[0].kind, "json_invalid");
}
