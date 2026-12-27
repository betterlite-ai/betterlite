use super::EntityScopeContext;
use crate::daily_activity_entities::agent::{AgentReportError, AgentScopes, AgentSelection};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use std::future::ready;

struct NoAgents;

impl AgentScopes for NoAgents {
    fn resolve_agents(
        &self,
        ids: Option<Vec<String>>,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentSelection, AgentReportError>> + Send {
        assert_eq!(key_identity(auth).user_id, Some("alice"));
        assert_eq!(ids, Some(vec!["other".to_owned()]));
        ready(Ok(AgentSelection {
            agent_ids: Some(Vec::new()),
            agent_metadata: EntityMetadata::new(),
        }))
    }
}

#[tokio::test]
async fn agent_empty_scope_stays_closed() {
    let lookup = user_lookup().unwrap();
    let caller = auth(Some("alice"), Some("internal_user"));
    let inputs = EntityScopeContext {
        auth: &caller,
        lookup: &lookup,
        database: None,
        agents: &NoAgents,
    };
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec!["other".to_owned()]);
    let result = resolve_entity_scope(Entity::Agent, &inputs, &query)
        .await
        .unwrap();
    assert_eq!(result.scope.as_ref().entity_ids, Some(Vec::new()));
    assert_eq!(result.entity_metadata, Some(EntityMetadata::new()));
}
