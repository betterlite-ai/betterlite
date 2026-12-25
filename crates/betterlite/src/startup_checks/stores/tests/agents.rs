use std::sync::Arc;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::jwt_claims::handler::AgentLookup as HandlerAgentLookup;
use betterlite_auth::jwt_keys::agent::AgentLookup;

use crate::startup_checks::stores::agents::RegistryAgents;

#[test]
fn agent_lookup_answers_an_agent_added_after_build() {
    let registry = Arc::new(AgentRegistry::default());
    let jwt_lookup: Arc<dyn AgentLookup> = Arc::new(RegistryAgents {
        registry: Arc::clone(&registry),
    });
    let handler_lookup: Arc<dyn HandlerAgentLookup> = Arc::new(RegistryAgents {
        registry: Arc::clone(&registry),
    });
    assert!(jwt_lookup.get_agent_by_name("late_agent").is_none());
    let agent: AgentResponse = serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"late_agent","agent_card_params":{"model":"gpt-4o"}}"#,
    )
    .unwrap();
    registry.register_agent(agent);
    let agents = jwt_lookup.get_agent_list();
    assert_eq!(agents.len(), 1_usize);
    assert_eq!(agents[0].agent_name, "late_agent");
    assert_eq!(
        jwt_lookup.get_agent_by_id("agent-1").unwrap().agent_name,
        "late_agent"
    );
    assert_eq!(
        jwt_lookup.get_agent_by_name("late_agent").unwrap().agent_id,
        "agent-1"
    );
    drop(handler_lookup);
}
