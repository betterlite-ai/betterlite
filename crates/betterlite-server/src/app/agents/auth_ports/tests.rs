#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::agent_caller::loaders::AgentCallerLoaders;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::auth_model_grants::access_source::AgentAccessSource as _;
use betterlite_auth::jwt_claims::handler::AgentLookup as HandlerAgentLookup;
use betterlite_auth::jwt_keys::agent::AgentLookup;
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

use super::access_source::RegistryAgentAccess;
use super::jwt_agents::RegistryJwtAgents;
use crate::app::agents::services::AgentServices;
use crate::app::agents::services::tests::{Groups, access_reads, caller_reads};
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const ONE_GROUP_AGENT: &str = r#"{"agent_id": "agent-3", "agent_name": "one-group",
    "agent_card_params": {"url": "http://one.example"}, "access_group_ids": ["group-1"]}"#;

const NO_GROUP_AGENT: &str = r#"{"agent_id": "agent-4", "agent_name": "no-group", "agent_card_params": {"url": "http://none.example"}}"#;

fn agent(wire: &str) -> AgentResponse {
    serde_json::from_str(wire).unwrap()
}

fn key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn access(state: &ServerState, groups: &Arc<Groups>) -> RegistryAgentAccess {
    RegistryAgentAccess {
        ceilings: Arc::new(AgentAccessGroups {
            reads: access_reads(state, groups),
        }),
        loaders: AgentCallerLoaders {
            reads: caller_reads(state, groups),
        },
    }
}

#[tokio::test]
async fn the_model_grant_slot_installs_the_registry_source() {
    let state = state_for(&empty_config());
    assert!(state.auth_model_grants.source.is_some());
}

#[tokio::test]
async fn the_source_shares_the_agent_services_ceilings_and_caller_reads() {
    let state = state_for(&empty_config());
    let services = AgentServices::new(&state.config, &state.shared);
    let source = RegistryAgentAccess::new(&services);
    assert!(Arc::ptr_eq(&source.ceilings, &services.grants.ceilings));
    assert!(Arc::ptr_eq(
        &source.loaders.reads.teams,
        &services.callers.teams
    ));
}

#[tokio::test]
async fn managed_policy_is_the_record_the_key_holds() {
    let state = state_for(&empty_config());
    let source = access(&state, &Arc::new(Groups::default()));
    let mut managed = key();
    assert!(source.managed_policy(None).is_none());
    assert!(source.managed_policy(Some(&managed)).is_none());
    managed.attach_server_only_fields(ServerOnlyFields {
        managed_agent_policy: Some(agent(ONE_GROUP_AGENT)),
        invoked_agent_id: None,
        invoked_agent_policy: None,
        source_team_rpm_limits: None,
    });
    let policy = source.managed_policy(Some(&managed)).unwrap();
    assert_eq!(policy.agent_id, "agent-3");
}

#[tokio::test]
async fn managed_ceilings_read_the_record_groups_from_the_writer() {
    let state = state_for(&empty_config());
    let groups = Arc::new(Groups::default());
    let source = access(&state, &groups);
    // the record is not registered, so only its own group ids can reach the reads
    let ceilings = source
        .managed_ceilings(&agent(ONE_GROUP_AGENT))
        .await
        .unwrap();
    assert_eq!(ceilings.len(), 1);
    assert_eq!(
        ceilings[0].agent_ids,
        BTreeSet::from([String::from("agent-2")])
    );
    assert_eq!(groups.reads(), vec![(String::from("group-1"), true)]);
}

#[tokio::test]
async fn managed_ceilings_of_a_record_without_groups_read_nothing() {
    let state = state_for(&empty_config());
    let groups = Arc::new(Groups::default());
    let source = access(&state, &groups);
    let ceilings = source
        .managed_ceilings(&agent(NO_GROUP_AGENT))
        .await
        .unwrap();
    assert!(ceilings.is_empty());
    assert!(groups.reads().is_empty());
}

#[tokio::test]
async fn unmanaged_ceiling_reads_the_registered_agent_groups_through_the_cache() {
    let state = state_for(&empty_config());
    state
        .shared
        .agents
        .registry
        .register_agent(agent(ONE_GROUP_AGENT));
    let groups = Arc::new(Groups::default());
    let source = access(&state, &groups);
    let ceiling = source.unmanaged_ceiling("agent-3").await.unwrap().unwrap();
    assert_eq!(ceiling.access_group_ids, vec![String::from("group-1")]);
    assert_eq!(ceiling.agent_ids, BTreeSet::from([String::from("agent-1")]));
    assert!(groups.reads().is_empty());
}

#[tokio::test]
async fn unmanaged_ceiling_of_an_unknown_agent_is_none() {
    let state = state_for(&empty_config());
    let groups = Arc::new(Groups::default());
    let source = access(&state, &groups);
    assert!(source.unmanaged_ceiling("agent-9").await.unwrap().is_none());
    assert!(groups.reads().is_empty());
}

#[tokio::test]
async fn a_key_acting_for_no_caller_has_no_caller_record_team_or_user() {
    let state = state_for(&empty_config());
    let groups = Arc::new(Groups::default());
    let source = access(&state, &groups);
    let plain = key();
    assert!(source.caller_auth(&plain).await.unwrap().is_none());
    assert!(source.caller_team(&plain).await.unwrap().is_none());
    assert!(source.caller_user(&plain).await.unwrap().is_none());
    assert!(groups.team_reads().is_empty());
}

#[test]
fn jwt_agents_answer_an_agent_added_after_build() {
    let registry = Arc::new(AgentRegistry::default());
    let jwt_lookup: Arc<dyn AgentLookup> = Arc::new(RegistryJwtAgents {
        registry: Arc::clone(&registry),
    });
    let handler_lookup: Arc<dyn HandlerAgentLookup> = Arc::new(RegistryJwtAgents {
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
