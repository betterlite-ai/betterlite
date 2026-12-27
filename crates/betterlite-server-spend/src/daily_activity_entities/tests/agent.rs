use super::EntityScopeContext;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_mcp::agent_daily_activity::ports::{
    AgentGrants, AgentsFeatureGate, FeatureError,
};
use betterlite_server_mcp::agent_daily_activity::postgres::AgentDatabase;
use betterlite_server_mcp::agent_daily_activity::scope::AgentActivityResolver;

struct Granted;
impl AgentGrants for Granted {
    async fn agent_access(&self, auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
        assert_eq!(key_identity(auth).user_id, Some("alice"));
        Ok(AgentAccess::Unrestricted)
    }
}
impl AgentsFeatureGate for Granted {
    async fn check_agents(&self, _: &UserAPIKeyAuth) -> Result<(), FeatureError> {
        Ok(())
    }
}

const AGENT_SEED: &str = r#"INSERT INTO "LiteLLM_AgentsTable" (agent_id,agent_name,agent_card_params,created_by,updated_by) VALUES
 ('owned','Alpha','{}','alice','alice'), ('other','Beta','{}','bob','bob');"#;

#[tokio::test]
async fn agent_resolves_owned_rows() {
    let database = Database::provision(AGENT_SEED).await;
    let lookup = user_lookup().unwrap();
    let agents = local_agents(&database);
    let caller = auth(Some("alice"), Some("internal_user"));
    let inputs = EntityScopeContext {
        auth: &caller,
        lookup: &lookup,
        database: None,
        agents: &agents,
    };
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![
        "other".to_owned(),
        "owned".to_owned(),
        "owned".to_owned(),
    ]);
    query.exclude_entity_ids = vec!["x".to_owned()];
    query.api_key_hash = Some("filter".to_owned());
    let result = resolve_entity_scope(Entity::Agent, &inputs, &query)
        .await
        .unwrap();
    database.close().await;
    let input = result.scope.as_ref();
    assert_eq!(input.table, DailyActivityTable::Agent);
    assert_eq!(input.entity_id_field, "agent_id");
    assert_eq!(
        input.entity_ids,
        Some(vec!["owned".to_owned(), "owned".to_owned()])
    );
    assert_eq!(input.exclude_entity_ids, query.exclude_entity_ids);
    assert_eq!(input.api_keys, Some(vec!["filter".to_owned()]));
    let metadata = result.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 1);
    assert_eq!(
        metadata["owned"]["agent_name"],
        Json::Text("Alpha".to_owned())
    );
}

fn local_agents(database: &Database) -> AgentActivityResolver<Granted, AgentDatabase, Granted> {
    let stores = RoutedStores::writer_only(database.store());
    AgentActivityResolver {
        grants: Granted,
        features: Granted,
        rows: AgentDatabase {
            stores: Some(stores),
        },
    }
}

#[tokio::test]
async fn agent_admin_reads_all_names() {
    let database = Database::provision(AGENT_SEED).await;
    let lookup = user_lookup().unwrap();
    let agents = local_agents(&database);
    let caller = auth(None, Some("proxy_admin"));
    let inputs = EntityScopeContext {
        auth: &caller,
        lookup: &lookup,
        database: None,
        agents: &agents,
    };
    let result = resolve_entity_scope(Entity::Agent, &inputs, &EMPTY_QUERY)
        .await
        .unwrap();
    database.close().await;
    assert_eq!(result.scope.as_ref().entity_ids, None);
    let metadata = result.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(
        metadata["other"]["agent_name"],
        Json::Text("Beta".to_owned())
    );
}
