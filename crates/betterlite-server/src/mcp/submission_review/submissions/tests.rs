#![cfg(test)]

use axum::http::StatusCode;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::server_payload::request::MCPApprovalStatus;
use betterlite_mcp::server_record::OAuth2Flow;
use rstest::rstest;
use serde::Deserialize;

use super::super::tests::support::{
    ADMIN_KEY, CreateBehavior, Fixture, INTERNAL_KEY, NO_ROLE_KEY, NO_TEAM_KEY, PENDING_ROW,
    REGISTER_BODY, REGISTER_CREDENTIALS_BODY, REGISTERED_AT, STDIO_BODY, TEAM_KEY,
    TEAM_NO_USER_KEY, VIEWER_KEY, admin, call, context, error_text, get, post, row, summary,
    viewer,
};
use super::{REGISTER_PATH, SUBMISSIONS_PATH};

const VIEWER_FORBIDDEN: &str = "Admin access required to view MCP server submissions.";
const REGISTER_ADMIN_FORBIDDEN: &str = "PROXY_ADMIN users should use POST /v1/mcp/server to create servers directly instead of the submission workflow.";
const TEAM_REQUIRED: &str =
    "Registration requires an API key associated with a team. Use a team-scoped key.";
const STDIO_FORBIDDEN: &str = "stdio MCP servers cannot be submitted via the user registration workflow. Ask a proxy admin to add this server via POST /v1/mcp/server or to declare it in config.yaml.";
const DATABASE_MESSAGE: &str = "Database not connected. Connect a database to your proxy";
const OAUTH_BODY: &str = r#"{"server_name":"oauth_server","transport":"http","url":"https://mcp.example.test/mcp","auth_type":"oauth2","token_url":"https://mcp.example.test/token","credentials":{"client_id":"client-id","client_secret":"client-secret"}}"#;
const INVALID_NAME_BODY: &str =
    r#"{"server_name":"bad-name","url":"https://mcp.example.test/sse","transport":"sse"}"#;

#[derive(Deserialize)]
struct SubmissionsReply {
    total: usize,
    pending_review: usize,
    active: usize,
    rejected: usize,
    items: Vec<McpServerTable>,
}

#[rstest]
#[case(ADMIN_KEY, StatusCode::OK)]
#[case(VIEWER_KEY, StatusCode::OK)]
#[case(INTERNAL_KEY, StatusCode::FORBIDDEN)]
#[case(NO_ROLE_KEY, StatusCode::FORBIDDEN)]
#[tokio::test]
async fn submissions_admit_only_the_two_admin_roles(
    #[case] key: &str,
    #[case] expected: StatusCode,
) {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&context(key)))).await;
    assert_eq!(reply.status(), expected);
    if expected == StatusCode::FORBIDDEN {
        assert_eq!(error_text(&reply), VIEWER_FORBIDDEN);
    }
}

#[tokio::test]
async fn submissions_keep_the_read_counts_and_redact_admin_credentials() {
    let fixture = Fixture::new();
    fixture.store().seed(PENDING_ROW);
    fixture
        .store()
        .set_summary(summary(5, 2, 2, 1, vec![row(PENDING_ROW)]));
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        fixture.journal(),
        vec!["store.get_mcp_submissions".to_owned()]
    );
    let body: SubmissionsReply = reply.json();
    assert_eq!(
        (body.total, body.pending_review, body.active, body.rejected),
        (5, 2, 2, 1)
    );
    let item = &body.items[0];
    assert_eq!(item.url.as_deref(), Some("https://mcp.example.test/sse"));
    assert_eq!(item.spec_path.as_deref(), Some("/spec.json"));
    let credentials = item.credentials.as_ref().unwrap();
    assert!(credentials.client_secret.is_none());
    assert_eq!(
        credentials
            .upstream_resource
            .as_ref()
            .and_then(Option::as_ref)
            .map(String::as_str),
        Some("resource")
    );
    assert_eq!(
        credentials
            .upstream_token_header
            .as_ref()
            .and_then(Option::as_ref)
            .map(String::as_str),
        Some("x-upstream")
    );
    let info = serde_json::to_string(item.mcp_info.as_ref().unwrap()).unwrap();
    assert!(info.contains("\"is_public\":false"));
}

#[tokio::test]
async fn submissions_sanitize_the_view_only_admins_items() {
    let fixture = Fixture::new();
    fixture
        .store()
        .set_summary(summary(3, 9, 9, 9, vec![row(PENDING_ROW)]));
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&viewer()))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: SubmissionsReply = reply.json();
    assert_eq!(
        (body.total, body.pending_review, body.active, body.rejected),
        (3, 9, 9, 9)
    );
    let item = &body.items[0];
    assert!(item.url.is_none());
    assert!(item.spec_path.is_none());
    assert!(item.credentials.is_none());
    assert!(item.pinned_tools.is_none());
    let info = serde_json::to_string(item.mcp_info.as_ref().unwrap()).unwrap();
    assert!(info.contains("\"is_public\":false"));
}

#[tokio::test]
async fn submissions_answer_the_generic_500_when_the_read_fails() {
    let fixture = Fixture::new();
    fixture.store().fail_summary();
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = reply.error();
    assert_eq!(body.message, "Internal server error");
    assert_eq!(body.kind, "internal_server_error");
}

#[tokio::test]
async fn submissions_answer_a_database_outage_with_no_db_connection() {
    let fixture = Fixture::new();
    fixture.store().fail_summary_with_outage();
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = reply.error();
    assert_eq!(body.message, TRANSIENT_MESSAGE);
    assert_eq!(body.kind, "no_db_connection");
    assert_eq!(body.param.as_deref(), Some("None"));
    assert_eq!(body.code.as_deref(), Some("503"));
}

// a native driver failure that is not an outage keeps this module's generic 500
#[tokio::test]
async fn submissions_answer_the_generic_500_for_a_non_outage_native_failure() {
    let fixture = Fixture::new();
    fixture.store().fail_summary_with_native_fault();
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = reply.error();
    assert_eq!(body.message, "Internal server error");
    assert_eq!(body.kind, "internal_server_error");
}

#[tokio::test]
async fn submissions_refuse_a_non_admin_before_the_database_check() {
    let fixture = Fixture::new().without_database();
    let reply = call(
        fixture.router(),
        get(SUBMISSIONS_PATH, Some(&context(INTERNAL_KEY))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_text(&reply), VIEWER_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn submissions_answer_the_database_text_on_a_proxy_without_a_database() {
    let fixture = Fixture::new().without_database();
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_text(&reply), DATABASE_MESSAGE);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn register_creates_a_pending_row_and_returns_the_redacted_row() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(
            REGISTER_PATH,
            Some(&context(TEAM_KEY)),
            REGISTER_CREDENTIALS_BODY,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    let body: McpServerTable = reply.json();
    assert_eq!(body.server_id, "test-generated");
    assert_eq!(
        body.approval_status.as_deref(),
        Some(MCPApprovalStatus::PendingReview.as_str())
    );
    assert_eq!(body.submitted_by.as_deref(), Some("test-submitter"));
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
    let calls = fixture.store().create_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].touched_by, "test-submitter");
    let stored = &calls[0].payload;
    assert_eq!(
        stored.approval_status.as_deref(),
        Some(MCPApprovalStatus::PendingReview.as_str())
    );
    assert_eq!(stored.submitted_by.as_deref(), Some("test-submitter"));
    assert_eq!(stored.submitted_at.as_deref(), Some(REGISTERED_AT));
    assert!(
        !fixture
            .journal()
            .iter()
            .any(|entry| entry.starts_with("registry."))
    );
}

#[tokio::test]
async fn register_falls_back_to_the_team_for_touched_by() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(
            REGISTER_PATH,
            Some(&context(TEAM_NO_USER_KEY)),
            REGISTER_BODY,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert_eq!(fixture.store().create_calls()[0].touched_by, "test-team");
}

#[tokio::test]
async fn register_stamps_the_omitted_oauth2_flow() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(TEAM_KEY)), OAUTH_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    let calls = fixture.store().create_calls();
    assert_eq!(
        calls[0].payload.oauth2_flow,
        Some(OAuth2Flow::ClientCredentials)
    );
}

#[tokio::test]
async fn register_refuses_a_proxy_admin() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&admin()), REGISTER_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_text(&reply), REGISTER_ADMIN_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn register_requires_a_team() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(NO_TEAM_KEY)), REGISTER_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_text(&reply), TEAM_REQUIRED);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn register_refuses_a_stdio_transport() {
    let fixture = Fixture::new().with_stdio();
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(TEAM_KEY)), STDIO_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_text(&reply), STDIO_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn register_validates_the_body_before_the_role_check() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&admin()), r#"{"transport":"http"}"#),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "value_error");
    assert_eq!(issues[0].loc, vec![String::from("body")]);
    assert_eq!(
        issues[0].msg,
        "Value error, url or spec_path is required for HTTP/SSE transport"
    );
}

#[tokio::test]
async fn register_normalizes_the_payload() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(TEAM_KEY)), INVALID_NAME_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error_text(&reply),
        "Server name cannot contain '-'. Use an alternative character instead Found: bad-name"
    );
    assert!(fixture.store().create_calls().is_empty());
}

#[tokio::test]
async fn register_checks_the_required_fields() {
    let fixture = Fixture::new().required_fields(&["description"]);
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(TEAM_KEY)), REGISTER_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error_text(&reply),
        "Submission is missing required fields: ['description']. Configure required fields via general_settings.mcp_required_fields."
    );
    assert!(fixture.store().create_calls().is_empty());
}

#[tokio::test]
async fn register_answers_the_identifier_conflict() {
    let fixture = Fixture::new();
    fixture.store().create_with(CreateBehavior::Conflict);
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(TEAM_KEY)), REGISTER_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error_text(&reply),
        "An MCP server with server_name 'test-server' already exists (server_id=test-existing). MCP server names and aliases must be unique, case-insensitive."
    );
}

#[tokio::test]
async fn register_answers_a_write_failure_with_the_litellm_text() {
    let fixture = Fixture::new();
    fixture.store().create_with(CreateBehavior::Fails);
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(TEAM_KEY)), REGISTER_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_text(&reply),
        "Error registering mcp server: the MCP server update has no server_id"
    );
}

// register catches every write failure itself, so even an outage keeps its own 500 text
#[tokio::test]
async fn register_answers_a_write_outage_with_its_own_500() {
    let fixture = Fixture::new();
    fixture.store().create_with(CreateBehavior::Outage);
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(TEAM_KEY)), REGISTER_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_text(&reply),
        "Error registering mcp server: database pool unavailable"
    );
}

#[tokio::test]
async fn register_answers_the_database_text_on_a_proxy_without_a_database() {
    let fixture = Fixture::new().without_database();
    let reply = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(TEAM_KEY)), REGISTER_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_text(&reply), DATABASE_MESSAGE);
    assert!(fixture.store().create_calls().is_empty());
}

#[tokio::test]
async fn register_checks_the_role_and_the_team_before_the_database() {
    let fixture = Fixture::new().without_database();
    let refused = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&admin()), REGISTER_BODY),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_text(&refused), REGISTER_ADMIN_FORBIDDEN);
    let teamless = call(
        fixture.router(),
        post(REGISTER_PATH, Some(&context(NO_TEAM_KEY)), REGISTER_BODY),
    )
    .await;
    assert_eq!(teamless.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_text(&teamless), TEAM_REQUIRED);
    assert!(fixture.store().create_calls().is_empty());
}
