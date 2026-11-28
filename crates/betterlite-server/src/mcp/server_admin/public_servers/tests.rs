#![cfg(test)]

use axum::http::StatusCode;
use serde::Deserialize;

use super::super::tests::support::{
    Fixture, MAKE_PUBLIC_PATH, MakePublicReply, NO_ROLE_KEY, NO_USER_KEY, admin, call, capture,
    context, post, viewer,
};

const SERVER_ONE: &str = r#"{"server_id":"test-srv-1","name":"test-weather","transport":"sse"}"#;
const SERVER_TWO: &str = r#"{"server_id":"test-srv-2","name":"test-other","transport":"http"}"#;
const ONE_ID: &str = r#"{"mcp_server_ids":["test-srv-1"]}"#;
const TWO_IDS: &str = r#"{"mcp_server_ids":["test-srv-1","test-srv-2"]}"#;
const UNKNOWN_ID: &str = r#"{"mcp_server_ids":["test-srv-1","test-missing"]}"#;
const EMPTY_IDS: &str = r#"{"mcp_server_ids":[]}"#;
const REPEATED_IDS: &str = r#"{"mcp_server_ids":["test-srv-1","test-srv-1"]}"#;

#[derive(Debug, Deserialize)]
struct SavedRoot {
    litellm_settings: SavedSettings,
}

#[derive(Debug, Deserialize)]
struct SavedSettings {
    #[serde(default)]
    callbacks: Vec<String>,
    public_mcp_servers: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SavedWithModels {
    litellm_settings: SavedSettings,
    model_list: Vec<SavedModel>,
}

#[derive(Debug, Deserialize)]
struct SavedModel {
    model_name: String,
}

fn fixture_with_one() -> Fixture {
    Fixture::new().with_registry_server(SERVER_ONE)
}

#[tokio::test]
async fn make_public_saves_the_list_and_answers_202() {
    let fixture = fixture_with_one();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    let body: MakePublicReply = reply.json();
    assert_eq!(body.message, "Successfully updated public mcp servers");
    assert_eq!(body.public_mcp_servers, vec!["test-srv-1"]);
    assert_eq!(body.updated_by.as_deref(), Some("test-admin"));
    assert_eq!(
        reply.text(),
        r#"{"message":"Successfully updated public mcp servers","public_mcp_servers":["test-srv-1"],"updated_by":"test-admin"}"#
    );
    assert_eq!(
        fixture.journal(),
        vec!["config.get_config", "config.save_config", "public.set"]
    );
    assert_eq!(fixture.public().ids(), vec!["test-srv-1"]);
    let saved: SavedRoot = fixture.config().saved_as();
    assert_eq!(
        saved.litellm_settings.public_mcp_servers,
        vec!["test-srv-1"]
    );
}

#[tokio::test]
async fn make_public_logs_the_new_list() {
    let fixture = fixture_with_one();
    let (captured, _guard) = capture();
    call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    assert!(
        captured
            .text()
            .contains("Updated public mcp servers to: [\"test-srv-1\"] by user: test-admin")
    );
}

#[tokio::test]
async fn make_public_works_without_a_database() {
    let fixture = Fixture::new()
        .without_database()
        .with_registry_server(SERVER_ONE);
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn make_public_reads_the_config_before_the_role_check() {
    let fixture = fixture_with_one();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&viewer()), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "Only proxy admins can update public mcp servers. Your role=proxy_admin_viewer"
    );
    assert_eq!(fixture.journal(), vec!["config.get_config"]);
}

#[tokio::test]
async fn make_public_fails_the_config_read_before_the_role_check() {
    let fixture = fixture_with_one();
    fixture.config().fail_reads();
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&viewer()), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.text_detail(),
        "the stored global config row is not a JSON object"
    );
    assert!(
        captured.text().contains(
            "Error making agent public: the stored global config row is not a JSON object"
        )
    );
}

#[tokio::test]
async fn make_public_prints_none_for_a_key_without_a_role() {
    let fixture = fixture_with_one();
    let caller = context(NO_ROLE_KEY);
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&caller), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "Only proxy admins can update public mcp servers. Your role=None"
    );
}

#[tokio::test]
async fn make_public_prints_none_without_a_key() {
    let fixture = fixture_with_one();
    let reply = call(fixture.router(), post(MAKE_PUBLIC_PATH, None, ONE_ID)).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "Only proxy admins can update public mcp servers. Your role=None"
    );
}

#[tokio::test]
async fn make_public_reports_the_first_unknown_id() {
    let fixture = fixture_with_one();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), UNKNOWN_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.text_detail(),
        "MCP Server with ID test-missing not found"
    );
    assert_eq!(fixture.journal(), vec!["config.get_config"]);
    assert!(fixture.public().ids().is_empty());
}

#[tokio::test]
async fn make_public_accepts_a_config_declared_server() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE);
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn make_public_accepts_a_database_server_and_keeps_the_order() {
    let fixture = Fixture::new()
        .with_registry_server(SERVER_ONE)
        .with_registry_server(SERVER_TWO);
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), TWO_IDS),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    let body: MakePublicReply = reply.json();
    assert_eq!(body.public_mcp_servers, vec!["test-srv-1", "test-srv-2"]);
    assert_eq!(fixture.public().ids(), vec!["test-srv-1", "test-srv-2"]);
}

#[tokio::test]
async fn make_public_creates_a_missing_litellm_settings_section() {
    let fixture = fixture_with_one();
    call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    let saved: SavedRoot = fixture.config().saved_as();
    assert_eq!(
        saved.litellm_settings.public_mcp_servers,
        vec!["test-srv-1"]
    );
}

#[tokio::test]
async fn make_public_replaces_a_null_litellm_settings_section() {
    let fixture = fixture_with_one();
    fixture.config().seed(r#"{"litellm_settings":null}"#);
    call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    let saved: SavedRoot = fixture.config().saved_as();
    assert_eq!(
        saved.litellm_settings.public_mcp_servers,
        vec!["test-srv-1"]
    );
}

#[tokio::test]
async fn make_public_keeps_the_other_config_entries() {
    let fixture = fixture_with_one();
    fixture.config().seed(
        r#"{"litellm_settings":{"callbacks":["custom"]},"model_list":[{"model_name":"test-model"}]}"#,
    );
    call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    let saved: SavedWithModels = fixture.config().saved_as();
    assert_eq!(saved.litellm_settings.callbacks, vec!["custom"]);
    assert_eq!(
        saved.litellm_settings.public_mcp_servers,
        vec!["test-srv-1"]
    );
    assert_eq!(saved.model_list[0].model_name, "test-model");
}

#[tokio::test]
async fn make_public_rejects_a_litellm_settings_value_that_is_not_an_object() {
    let fixture = fixture_with_one();
    fixture.config().seed(r#"{"litellm_settings":5}"#);
    let (captured, _guard) = capture();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.text_detail(),
        "litellm_settings must be an object, got 5"
    );
    assert!(
        captured
            .text()
            .contains("Error making agent public: litellm_settings must be an object, got 5")
    );
    assert_eq!(fixture.journal(), vec!["config.get_config"]);
}

#[tokio::test]
async fn make_public_save_failure_is_500_and_skips_the_live_list() {
    let fixture = fixture_with_one();
    fixture.config().fail_writes();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.text_detail(),
        "the stored global config row is not a JSON object"
    );
    assert_eq!(
        fixture.journal(),
        vec!["config.get_config", "config.save_config"]
    );
    assert!(fixture.public().ids().is_empty());
}

#[tokio::test]
async fn make_public_answers_null_updated_by_for_a_key_without_a_user() {
    let fixture = fixture_with_one();
    let caller = context(NO_USER_KEY);
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&caller), ONE_ID),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    let body: MakePublicReply = reply.json();
    assert!(body.updated_by.is_none());
    assert!(reply.text().ends_with(r#""updated_by":null}"#));
}

#[tokio::test]
async fn make_public_accepts_an_empty_list() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), EMPTY_IDS),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    let body: MakePublicReply = reply.json();
    assert!(body.public_mcp_servers.is_empty());
    let saved: SavedRoot = fixture.config().saved_as();
    assert!(saved.litellm_settings.public_mcp_servers.is_empty());
    assert!(fixture.public().ids().is_empty());
}

#[tokio::test]
async fn make_public_rejects_a_body_without_the_list() {
    let fixture = fixture_with_one();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].loc, vec!["body", "mcp_server_ids"]);
    assert_eq!(issues[0].msg, "Field required");
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn make_public_rejects_a_list_of_the_wrong_type() {
    let fixture = fixture_with_one();
    let reply = call(
        fixture.router(),
        post(
            MAKE_PUBLIC_PATH,
            Some(&admin()),
            r#"{"mcp_server_ids":"test-srv-1"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let issues = reply.issues();
    assert_eq!(issues[0].kind, "value_error");
    assert_eq!(issues[0].loc, vec!["body", "mcp_server_ids"]);
}

#[tokio::test]
async fn make_public_stores_repeated_ids_unchanged() {
    let fixture = fixture_with_one();
    let reply = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), REPEATED_IDS),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    let body: MakePublicReply = reply.json();
    assert_eq!(body.public_mcp_servers, vec!["test-srv-1", "test-srv-1"]);
    assert_eq!(fixture.public().ids(), vec!["test-srv-1", "test-srv-1"]);
}
