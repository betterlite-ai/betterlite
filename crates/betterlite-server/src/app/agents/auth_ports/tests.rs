#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::agent_caller::loaders::AgentCallerLoaders;
use betterlite_auth::agent_policy::{AgentResponse, ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::error::AgentStoreError;
use betterlite_auth::agent_store::records::{
    AuthenticationFilter, BindingKey, FindResult, IdentityRecord, IdentityRecords,
};
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{
    AgentIdentity as _, AuthError, IdentityEvidence,
};
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_model_grants::access_source::AgentAccessSource as _;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_claims::handler::AgentLookup as HandlerAgentLookup;
use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_auth::jwt_keys::agent::AgentLookup;
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};

use super::access_source::RegistryAgentAccess;
use super::identity::StoreAgentIdentity;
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

const BOUND_CLAIMS: &str = r#"{"iss":"issuer","tid":"tenant","azp":"client"}"#;

fn verified_claims(text: &str) -> VerifiedClaims {
    let claims: TypedValue = serde_json::from_str(text).unwrap();
    VerifiedClaims::new(claims, JwtAuthSettings::default(), Vec::new())
}

fn managed_agent(binding_revision: Option<&str>) -> ManagedAgentContext {
    ManagedAgentContext {
        agent_id: String::from("agent-1"),
        binding_revision: binding_revision.map(str::to_owned),
        mode: ManagedAgentMode::Autonomous,
        user_id: None,
        subject_oid: None,
    }
}

// a database whose pool never opens, so every read and write is an outage
fn unreachable_store() -> AgentIdentityStore {
    AgentIdentityStore::from_client(&PostgresStore { pool: None }, None)
}

// the identity table of a binding that still matches; it keeps every revision it was asked to record
#[derive(Default)]
struct MatchingBinding(Mutex<Vec<String>>);

#[async_trait]
impl IdentityRecords for MatchingBinding {
    async fn find_unique(&self, _key: &BindingKey<'_>) -> FindResult<IdentityRecord> {
        Ok(None)
    }

    async fn update_many(
        &self,
        filter: &AuthenticationFilter<'_>,
        _at: DateTime<Utc>,
    ) -> Result<u64, AgentStoreError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(filter.revision.to_owned());
        Ok(1)
    }
}

#[tokio::test]
async fn the_dispatch_slot_installs_one_store_identity() {
    let state = state_for(&empty_config());
    let first = state.auth_backend_dispatch.ports().agents.unwrap();
    let second = state.auth_backend_dispatch.ports().agents.unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    // the test state has no database, so the installed lookup binds no agent
    let resolved = first.resolve(&verified_claims(BOUND_CLAIMS)).await.unwrap();
    assert!(resolved.is_none());
}

#[tokio::test]
async fn identity_without_a_database_is_unbound() {
    let identity = StoreAgentIdentity { store: None };
    let resolved = identity
        .resolve(&verified_claims(BOUND_CLAIMS))
        .await
        .unwrap();
    assert!(resolved.is_none());
    // resolve_managed_agent returns before it reads the claims, so untyped ones are unbound too
    let untyped = identity.resolve(&verified_claims("[1]")).await.unwrap();
    assert!(untyped.is_none());
}

#[tokio::test]
async fn identity_without_a_database_records_policy_unavailable() {
    let identity = StoreAgentIdentity { store: None };
    let error = identity
        .record(&managed_agent(Some("revision")))
        .await
        .unwrap_err();
    let AuthError::Identity(failure) = error else {
        panic!("a missing store is an identity failure");
    };
    assert_eq!(failure.status, 503);
    assert_eq!(failure.message, "Agent policy could not be loaded");
}

#[tokio::test]
async fn identity_lookup_outage_is_policy_unavailable() {
    let identity = StoreAgentIdentity {
        store: Some(unreachable_store()),
    };
    let error = identity
        .resolve(&verified_claims(BOUND_CLAIMS))
        .await
        .unwrap_err();
    let AuthError::Identity(failure) = error else {
        panic!("a failed lookup is an identity failure");
    };
    assert_eq!(failure.status, 503);
    assert_eq!(failure.message, "Agent identity could not be loaded");
}

#[tokio::test]
async fn identity_binding_denial_is_403_with_its_message() {
    let identity = StoreAgentIdentity {
        store: Some(unreachable_store()),
    };
    let error = identity.record(&managed_agent(None)).await.unwrap_err();
    let AuthError::Identity(failure) = error else {
        panic!("a denied record is an identity failure");
    };
    assert_eq!(failure.status, 403);
    assert_eq!(
        failure.message,
        "Agent authentication requires a binding revision"
    );
}

#[tokio::test]
async fn identity_records_the_revision_through_the_store() {
    let binding = Arc::new(MatchingBinding::default());
    let identity = StoreAgentIdentity {
        store: Some(AgentIdentityStore {
            identities: Arc::<MatchingBinding>::clone(&binding),
            ..unreachable_store()
        }),
    };
    let evidence = identity
        .record(&managed_agent(Some("revision-2")))
        .await
        .unwrap();
    assert_eq!(evidence, IdentityEvidence);
    let recorded = binding
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(recorded, vec![String::from("revision-2")]);
}

#[tokio::test]
async fn identity_untyped_claims_are_internal_errors() {
    let identity = StoreAgentIdentity {
        store: Some(unreachable_store()),
    };
    let error = identity.resolve(&verified_claims("[1]")).await.unwrap_err();
    let AuthError::Failure(failure) = error else {
        panic!("untyped claims are an internal failure");
    };
    assert_eq!(as_proxy_exception(&failure).exception().code, "500");
}
