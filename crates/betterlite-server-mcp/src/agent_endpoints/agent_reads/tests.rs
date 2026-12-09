#![cfg(test)]

mod support;

use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;
use rust_decimal::Decimal;

use self::support::Database;
use super::postgres::PgAgentReads;
use super::{AgentKeyRow, AgentReads as _, AgentSpendRow};

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn reads_without_a_store() -> PgAgentReads {
    PgAgentReads { store: None }
}

fn reads_over_a_store_without_a_pool() -> PgAgentReads {
    let store = PostgresStore { pool: None };
    PgAgentReads {
        store: Some(Arc::new(store)),
    }
}

fn reads_over(database: &Database) -> PgAgentReads {
    PgAgentReads {
        store: Some(Arc::new(database.store())),
    }
}

#[test]
fn has_database_follows_the_configured_store() {
    assert!(!reads_without_a_store().has_database());
    assert!(reads_over_a_store_without_a_pool().has_database());
}

#[tokio::test]
async fn an_empty_id_list_answers_empty_before_any_session() {
    let reads = reads_over_a_store_without_a_pool();
    assert!(reads.spend_rows(&[]).await.unwrap().is_empty());
    assert!(reads.key_rows(&[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_missing_store_answers_the_no_database_text() {
    let reads = reads_without_a_store();
    assert_eq!(
        reads
            .spend_rows(&ids(&["agent-1"]))
            .await
            .unwrap_err()
            .to_string(),
        "no database is connected"
    );
    assert_eq!(
        reads
            .key_rows(&ids(&["agent-1"]))
            .await
            .unwrap_err()
            .to_string(),
        "no database is connected"
    );
    assert_eq!(
        reads.agent_row("agent-1").await.unwrap_err().to_string(),
        "no database is connected"
    );
}

#[tokio::test]
async fn spend_rows_read_only_the_named_agents() {
    let database = Database::start().await;
    database
        .run(
            r#"INSERT INTO "LiteLLM_AgentsTable"
                   (agent_id, agent_name, agent_card_params, spend, created_by, updated_by)
               VALUES ('agent-1', 'one', '{}'::jsonb, 1.25, 'creator', 'creator'),
                      ('agent-2', 'two', '{}'::jsonb, 2.5, 'creator', 'creator'),
                      ('agent-3', 'three', '{}'::jsonb, 3.75, 'creator', 'creator');"#,
        )
        .await;
    let mut rows = reads_over(&database)
        .spend_rows(&ids(&["agent-1", "agent-3"]))
        .await
        .unwrap();
    rows.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
    assert_eq!(
        rows,
        vec![
            AgentSpendRow {
                agent_id: String::from("agent-1"),
                spend: 1.25,
            },
            AgentSpendRow {
                agent_id: String::from("agent-3"),
                spend: 3.75,
            },
        ]
    );
    database.close().await;
}

#[tokio::test]
async fn key_rows_read_only_the_exposed_columns() {
    let database = Database::start().await;
    database
        .run(
            r#"INSERT INTO "LiteLLM_VerificationToken"
                   (token, key_alias, key_name, agent_id, spend, user_id, metadata)
               VALUES ('hashed-1', 'alias-1', 'name-1', 'agent-1', 9.5, 'user-1', '{"team":"secret"}'),
                      ('hashed-2', NULL, NULL, 'agent-2', 0.0, NULL, '{}'),
                      ('hashed-3', 'alias-3', NULL, NULL, 1.0, NULL, '{}');"#,
        )
        .await;
    let mut rows = reads_over(&database)
        .key_rows(&ids(&["agent-1", "agent-2", "agent-3"]))
        .await
        .unwrap();
    rows.sort_by(|left, right| left.token.cmp(&right.token));
    assert_eq!(
        rows,
        vec![
            AgentKeyRow {
                agent_id: String::from("agent-1"),
                token: String::from("hashed-1"),
                key_alias: Some(String::from("alias-1")),
                key_name: Some(String::from("name-1")),
            },
            AgentKeyRow {
                agent_id: String::from("agent-2"),
                token: String::from("hashed-2"),
                key_alias: None,
                key_name: None,
            },
        ]
    );
    database.close().await;
}

#[tokio::test]
async fn agent_row_decodes_the_object_permission_and_identity() {
    let database = Database::start().await;
    database
        .run(
            r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, mcp_servers, agents)
               VALUES ('perm-1', ARRAY['server-a'], ARRAY['agent-1']);
               INSERT INTO "LiteLLM_AgentsTable"
                   (agent_id, agent_name, agent_card_params, object_permission_id, spend,
                    created_by, updated_by)
               VALUES ('agent-1', 'support', '{}'::jsonb, 'perm-1', 4.5, 'creator', 'creator');
               INSERT INTO "LiteLLM_AgentIdentity"
                   (agent_id, provider, issuer, tenant_id, client_id, revision)
               VALUES ('agent-1', 'microsoft_entra', 'https://login.example/v2.0',
                       '550e8400-e29b-41d4-a716-446655440000',
                       '550e8400-e29b-41d4-a716-446655440001', 'rev-1');"#,
        )
        .await;
    let agent = reads_over(&database)
        .agent_row("agent-1")
        .await
        .unwrap()
        .expect("the stored agent");
    assert_eq!(agent.agent_id, "agent-1");
    assert_eq!(agent.spend, Some(Decimal::new(45, 1)));
    assert!(agent.identity.is_some());
    assert_eq!(
        agent
            .object_permission
            .as_ref()
            .and_then(|permission| permission.mcp_servers.as_ref()),
        Some(&Some(vec![String::from("server-a")]))
    );
    database.close().await;
}

#[tokio::test]
async fn agent_row_answers_none_for_a_missing_agent() {
    let database = Database::start().await;
    let agent = reads_over(&database).agent_row("missing").await.unwrap();
    assert!(agent.is_none());
    database.close().await;
}

#[tokio::test]
async fn agent_row_wraps_an_unreadable_row() {
    let database = Database::start().await;
    database
        .run(
            r#"INSERT INTO "LiteLLM_AgentsTable"
                   (agent_id, agent_name, agent_card_params, created_by, updated_by)
               VALUES ('agent-1', 'support', '{}'::jsonb, 'creator', 'creator');
               INSERT INTO "LiteLLM_AgentIdentity"
                   (agent_id, provider, issuer, tenant_id, client_id, revision)
               VALUES ('agent-1', 'microsoft_entra', 'https://login.example/v2.0',
                       'sentinel-tenant', '550e8400-e29b-41d4-a716-446655440001', 'rev-1');"#,
        )
        .await;
    let error = reads_over(&database)
        .agent_row("agent-1")
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "the agent identity row is unreadable");
    database.close().await;
}
