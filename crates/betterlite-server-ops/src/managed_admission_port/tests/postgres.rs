#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_auth::agent_policy::ManagedAgentContext;
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::auth_admission::ports::ManagedAdmission as _;
use betterlite_auth::managed_admission::managed_token;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;

use super::{Decision, StoredTargets, admitted, autonomous, decision, granted, port, refused};
use crate::key_persistence::fixtures::database::TestDatabase;

const AGENT_ID: &str = "agent-db";
const AGENT_KEY: &str = "sk-managed-agent-key";

const SEED_AGENT: &str = r#"INSERT INTO "LiteLLM_AgentsTable"
    (agent_id, agent_name, agent_card_params, created_by, updated_by, identity_managed)
    VALUES ($1, $1, '{}', 'seed', 'seed', true)"#;
const SEED_BINDING: &str = r#"INSERT INTO "LiteLLM_AgentIdentity"
    (agent_id, provider, issuer, tenant_id, client_id, revision)
    VALUES ($1, 'microsoft_entra', 'issuer', 'tenant', 'client', 'rev-1')"#;
const SEED_RETIRED: &str = r#"INSERT INTO "LiteLLM_RetiredAgent" (original_agent_id) VALUES ($1)"#;
const SEED_AGENT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" (token, agent_id, metadata)
    VALUES ($1, $2, '{}'::jsonb)"#;

// the stored agent key, narrowed to the columns admission reads, admitted through the real identity store
async fn admit_stored_key(
    database: &TestDatabase,
    context: Option<ManagedAgentContext>,
) -> Decision {
    database
        .execute(SEED_AGENT_KEY, &[&hash_token(AGENT_KEY), &AGENT_ID])
        .await
        .unwrap();
    let row = database.key_row(AGENT_KEY).await.unwrap().unwrap();
    let bound: BTreeMap<String, JsonData> = row
        .into_iter()
        .filter(|(column, _)| column == "token" || column == "agent_id")
        .collect();
    let mut auth = managed_token(bound, context).unwrap();
    let store = AgentIdentityStore::from_client(database.store(), None);
    let targets = StoredTargets {
        rows: Some(BTreeMap::new()),
    };
    let admission = port(Some(store), targets, Ok(granted(&[])));
    let outcome = admission.admit(&mut auth).await;
    decision(outcome, &auth)
}

#[tokio::test]
async fn postgres_store_admits_a_key_bound_to_a_managed_agent() {
    let database = TestDatabase::start().await.unwrap();
    database.execute(SEED_AGENT, &[&AGENT_ID]).await.unwrap();
    database.execute(SEED_BINDING, &[&AGENT_ID]).await.unwrap();
    let answer = admit_stored_key(&database, Some(autonomous(AGENT_ID))).await;
    database.close().await.unwrap();
    assert_eq!(answer, admitted(AGENT_ID));
}

#[tokio::test]
async fn postgres_store_refuses_a_key_whose_agent_was_retired() {
    let database = TestDatabase::start().await.unwrap();
    database.execute(SEED_RETIRED, &[&AGENT_ID]).await.unwrap();
    let answer = admit_stored_key(&database, None).await;
    database.close().await.unwrap();
    assert_eq!(answer, refused(403, "Agent no longer exists"));
}
