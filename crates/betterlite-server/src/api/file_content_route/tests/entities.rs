use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::file_credentials::catalog::DeploymentRow;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser as _;
use secrecy::{ExposeSecret as _, SecretString};

use super::support;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_ModelTable" (id BIGINT PRIMARY KEY, aliases JSONB);
CREATE TABLE "LiteLLM_TeamTable" (
  team_id TEXT PRIMARY KEY, model_id BIGINT, admins TEXT[], members TEXT[], models TEXT[],
  team_member_permissions TEXT[], access_group_ids TEXT[], policies TEXT[], default_team_member_models TEXT[]
);
CREATE TABLE "LiteLLM_BudgetTable" (budget_id TEXT PRIMARY KEY, allowed_models TEXT[]);
CREATE TABLE "LiteLLM_TeamMembership" (user_id TEXT, team_id TEXT, budget_id TEXT);
CREATE TABLE "LiteLLM_ProjectTable" (project_id TEXT PRIMARY KEY, models TEXT[], budget_id TEXT);
INSERT INTO "LiteLLM_TeamTable" (team_id, models) VALUES ('team', ARRAY['chat']), ('restricted', ARRAY['other']);
INSERT INTO "LiteLLM_BudgetTable" VALUES ('member-budget', ARRAY['other']);
INSERT INTO "LiteLLM_TeamMembership" VALUES ('member', 'team', 'member-budget');
INSERT INTO "LiteLLM_ProjectTable" VALUES ('restricted-project', ARRAY['other'], NULL);
"#;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Arc<ServerState>) {
    let configured = Environment::parse_from(["file-content-entities"])
        .url
        .map(SecretString::from);
    let database =
        PostgresFixture::provision_with_statements(configured.as_ref(), vec![SCHEMA.to_owned()])
            .resolve()
            .await
            .unwrap();
    let lookup = BTreeMap::from([(
        String::from("CONTENT_TEST_DB"),
        database.options.url.expose_secret().to_owned(),
    )]);
    let config = ConfigLoader { lookup }
        .load("general_settings:\n  database_url: os.environ/CONTENT_TEST_DB\n")
        .unwrap();
    (database, state_for(&config))
}

#[rstest::rstest]
#[case::team(r#"{"team_id":"restricted"}"#, StatusCode::FORBIDDEN)]
#[case::member(r#"{"team_id":"team","user_id":"member"}"#, StatusCode::FORBIDDEN)]
#[case::project(r#"{"project_id":"restricted-project"}"#, StatusCode::FORBIDDEN)]
#[case::allowed(r#"{"team_id":"team","user_id":"unrestricted"}"#, StatusCode::OK)]
#[tokio::test]
async fn production_entity_grants_gate_content(#[case] key: &str, #[case] expected: StatusCode) {
    let (database, state) = database().await;
    let fixture = support::fixture(
        support::Catalog::with(&[("chat", r#"{"custom_llm_provider":"openai"}"#)]),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    fixture
        .opener
        .replies(vec![Ok(support::buffered_reply(200, &[], b"allowed"))]);
    let mut request = support::request(
        "GET",
        "/v1/files/f/content?model=chat",
        Some(key),
        &[],
        None,
    );
    request.extensions_mut().insert(state);
    let (status, _, body) = support::read(support::send(&fixture, request).await).await;
    assert_eq!(
        status,
        expected,
        "{}",
        String::from_utf8(body.clone()).unwrap()
    );
    if expected == StatusCode::OK {
        assert_eq!(body, b"allowed");
        assert_eq!(fixture.opener.recorded().len(), 1);
    } else {
        assert!(fixture.opener.recorded().is_empty());
        assert_eq!(support::error_body(&body)["error"]["param"], "model");
    }
    database.close_async().await.unwrap();
}

#[rstest::rstest]
#[case::group("chat", "files", "", StatusCode::OK)]
#[case::other("chat", "other", "", StatusCode::FORBIDDEN)]
#[case::provider("gpt-4o", "openai/*", "", StatusCode::OK)]
#[case::alias(
    "alias",
    "chat",
    "litellm_settings:\n  model_alias_map: {alias: chat}\n",
    StatusCode::OK
)]
#[case::router_alias(
    "alias",
    "chat",
    "router_settings:\n  model_group_alias: {alias: chat}\n",
    StatusCode::OK
)]
#[tokio::test]
async fn encoded_model_uses_catalog_access_group(
    #[case] model: &str,
    #[case] group: &str,
    #[case] yaml: &str,
    #[case] expected: StatusCode,
) {
    let mut catalog = support::Catalog::with(&[(model, r#"{"custom_llm_provider":"openai"}"#)]);
    catalog.rows.push(DeploymentRow {
        model_name: String::from("chat"),
        model_info: support::object(r#"{"access_groups":["files"]}"#),
    });
    let fixture = support::fixture(catalog, support::Grants::default(), false, None, Vec::new());
    fixture
        .opener
        .replies(vec![Ok(support::buffered_reply(200, &[], b"allowed"))]);
    let encoded = support::encoded(&format!("litellm:file-7;model,{model}"));
    let mut request = support::request(
        "GET",
        &format!("/v1/files/{encoded}/content"),
        Some(&format!(r#"{{"models":["{group}"]}}"#)),
        &[],
        None,
    );
    request.extensions_mut().insert(state_for(
        &ConfigLoader {
            lookup: BTreeMap::new(),
        }
        .load(yaml)
        .unwrap(),
    ));
    let (status, _, body) = support::read(support::send(&fixture, request).await).await;
    assert_eq!(
        status,
        expected,
        "{}",
        String::from_utf8(body.clone()).unwrap()
    );
    if expected == StatusCode::OK {
        assert_eq!(body, b"allowed");
        assert_eq!(fixture.opener.recorded()[0].file_id, "file-7");
    } else {
        assert!(fixture.opener.recorded().is_empty());
    }
}
