#![cfg(test)]

use super::{
    Body, RouterConstruction, VALIDATION, caller_through_key_stage, post, rstest, to_bytes,
};
use crate::{
    server::{chat_setup::chat_executor, shared_state::shared},
    state::ServerState,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::{SeedableRng as _, rngs::StdRng};
use secrecy::{ExposeSecret as _, SecretString};
use std::{collections::BTreeMap, sync::Arc};
use tokio_postgres::NoTls;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const SEED: &str = r#"INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles, team_member_permissions, models)
VALUES ('t', '[{"user_id":"me","role":"user"},{"user_id":"admin","role":"admin"}]', ARRAY['/auto_router/manage'], ARRAY['allowed','restricted'])"#;
const MODELS: &str = "
model_list:
  - model_name: allowed
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-fake}
  - model_name: restricted
    litellm_params: {model: openai/gpt-4o, api_key: sk-fake}
";

async fn database() -> (PostgresFixture, Arc<ServerState>) {
    let url = Environment::parse_from(["preview"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    pool.get().await.unwrap().batch_execute(SEED).await.unwrap();
    let address = fixture.options.url.expose_secret();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  database_url: \"{address}\"\n{MODELS}"
    ))
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(2)).unwrap();
    let mut services = shared(
        Arc::clone(&chat.bundled_catalog),
        chat.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    services.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    services
        .router
        .install_from_config(&config, false, RouterConstruction::default())
        .unwrap();
    let state = ServerState::new(&config, Arc::new(chat), Arc::new(services));
    (fixture, Arc::new(state))
}

const DENIED: &str = r#"{"tiers":{"SIMPLE":["allowed"]},"classifier_type":"llm","classifier_llm_config":{"model":"restricted"}}"#;
const VALID: &str = r#"{"valid":true,"error":null}"#;
#[rstest]
#[case::valid("me", r#"{"tiers":{"SIMPLE":["allowed"]}}"#, 200, VALID)]
#[case::invalid(
    "me",
    r#"{"plugins":[]}"#,
    400,
    r#"{"detail":"Invalid member auto-router configuration at plugins."}"#
)]
#[case::denied("me", DENIED, 403, r#"{"error":{"message":"The requested model 'restricted' is not available for this API key, or the model name is invalid. Check the models available to you and try again.","type":"key_model_access_denied","param":"model","code":"403"}}"#)]
#[case::admin("admin", DENIED, 200, VALID)]
#[tokio::test]
async fn router_preview_validation_behaviors(
    #[case] user: &str,
    #[case] config: &str,
    #[case] status: u16,
    #[case] expected: &str,
) {
    let (fixture, state) = Box::pin(database()).await;
    let actor = caller_through_key_stage(&format!(
        r#"{{"user_id":"{user}","user_role":"internal_user","team_id":"t","models":["allowed"]}}"#
    ));
    let body = format!(r#"{{"team_id":"t","complexity_router_config":{config}}}"#);
    let response = post(&state, Some(actor), VALIDATION, Body::from(body)).await;
    let actual = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    drop(state);
    fixture.close_async().await.unwrap();
    assert_eq!(actual, status, "{bytes:?}");
    assert_eq!(bytes, expected);
}
