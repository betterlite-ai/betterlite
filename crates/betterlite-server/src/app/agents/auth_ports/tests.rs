#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{poll_fn, ready};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::admitted_user::{ReadFault, UserReads as _};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::reads::{GrantSources, HumanSources};
use betterlite_auth::agent_access::resolver::AgentAccessResolver;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::agent_caller::error::AgentCallerError;
use betterlite_auth::agent_caller::loaders::AgentCallerLoaders;
use betterlite_auth::agent_policy::caller::AgentCaller;
use betterlite_auth::agent_policy::{AgentResponse, ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::cache::ManagementObjectCache;
use betterlite_auth::agent_store::error::AgentStoreError;
use betterlite_auth::agent_store::records::{
    AgentRecords, AuthenticationFilter, BindingKey, FindResult, IdentityRecord, IdentityRecords,
};
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{
    AgentIdentity as _, AuthError, IdentityEvidence,
};
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::auth_model_grants::access_source::AgentAccessSource as _;
use betterlite_auth::auth_model_grants::ceiling::check_agent_ceiling;
use betterlite_auth::auth_model_grants::error::AgentModelGrantsError;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_user_lookup::cache::UserCache;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_claims::handler::{AgentLookup as HandlerAgentLookup, JwtHandler};
use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_auth::jwt_keys::agent::AgentLookup;
use betterlite_auth::jwt_team_authorization::managed::{Delegation, ManagedAgentTeam};
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::{scoped_source_auth, source_identity};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use rstest::rstest;
use secrecy::SecretString;

use super::access_source::RegistryAgentAccess;
use super::identity::StoreAgentIdentity;
use super::jwt_agents::RegistryJwtAgents;
use super::subjects::reads::SubjectReads;
use super::team::ResolverAgentTeam;
use crate::app::agents::services::AgentServices;
use crate::app::agents::services::targets::StoreTargets;
use crate::app::agents::services::tests::{Groups, access_reads, caller_reads};
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;
use crate::state::jwt_provisioning::build::build;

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
    let mut reads = access_reads(state, groups);
    // The in-memory group store stands in for the database even in a pool-free test state.
    reads.has_database = true;
    RegistryAgentAccess {
        ceilings: Arc::new(AgentAccessGroups { reads }),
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
async fn managed_policy_replaces_the_registered_ceiling() {
    let state = state_for(&empty_config());
    let registered = agent(ONE_GROUP_AGENT);
    let mut policy = registered.clone();
    policy.access_group_ids = None;
    state.shared.agents.registry.register_agent(registered);
    let source = access(&state, &Arc::new(Groups::default()));
    let fields = serde_json::from_str(r#"{"agent_id":"agent-3"}"#).unwrap();
    let mut token = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let model = RequestedModels::One(String::from("model"));
    let context = ModelAccessContext {
        view: None,
        global_model_aliases: &BTreeMap::new(),
        compaction: None,
        provider: &UnresolvedProviderInference,
        max_recurse_depth: 10,
    };
    let denied = check_agent_ceiling(&model, Some(&token), Some(&source), &context).await;
    assert!(matches!(denied, Err(AgentModelGrantsError::Denied(_))));
    token.attach_server_only_fields(ServerOnlyFields {
        managed_agent_policy: Some(policy),
        invoked_agent_id: None,
        invoked_agent_policy: None,
        source_team_rpm_limits: None,
    });
    check_agent_ceiling(&model, Some(&token), Some(&source), &context)
        .await
        .unwrap();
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
    let handler = JwtHandler::default().bind_agent_lookup(Arc::clone(&handler_lookup));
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
    assert!(Arc::ptr_eq(&handler.agent_lookup.unwrap(), &handler_lookup));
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

struct TeamMembers;

impl HumanSources for TeamMembers {
    fn reload_admitted_key(
        &self,
        _key_hash: &SecretString,
        _check_db_only: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AgentAccessError>> + Send {
        poll_fn(|_| panic!("delegation reloads a human, never a key"))
    }

    fn reload_admitted_user(
        &self,
        user_id: &str,
        requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AgentAccessError>> + Send {
        assert!(requires_fresh_policy);
        if user_id == "unavailable" {
            return ready(Err(AgentAccessError::PolicyUnavailable));
        }
        assert_eq!(user_id, "member");
        let fields = serde_json::from_str(r#"{"user_id":"member"}"#).unwrap();
        ready(Ok(
            UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
        ))
    }

    fn admitted_subject_sources(
        &self,
        human: &UserAPIKeyAuth,
        allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, AgentAccessError>> + Send {
        assert_eq!(source_identity(human).user_id, Some("member"));
        assert!(allowed_team_ids.is_none());
        ready(Ok(vec![
            scoped_source_auth(human, None, None, true),
            scoped_source_auth(human, Some("green"), None, false),
            scoped_source_auth(human, Some("blue"), None, false),
        ]))
    }

    fn effective_contexts(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, AgentAccessError>> + Send {
        poll_fn(|_| panic!("delegation uses admitted sources directly"))
    }
}

struct TeamGrants;

impl GrantSources for TeamGrants {
    fn key_team_access(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        assert!(strict);
        let id = if source_identity(auth.unwrap()).team_id.is_some() {
            "agent-3"
        } else {
            "agent-4"
        };
        ready(Ok(AgentAccess::Restricted(BTreeSet::from([id.to_owned()]))))
    }

    fn caller_access(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
        _strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        ready(Ok(AgentAccess::Unrestricted))
    }

    fn key_access_strict(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        poll_fn(|_| panic!("the human holds no managed policy"))
    }

    fn access_group_ceiling(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
        _strict: bool,
    ) -> impl Future<Output = Result<Option<BTreeSet<String>>, AgentAccessError>> + Send {
        ready(Ok(None))
    }

    fn managed_ceilings(
        &self,
        _agent_id: &str,
        _access_group_ids: &[String],
    ) -> impl Future<Output = Result<Vec<BTreeSet<String>>, AgentAccessError>> + Send {
        poll_fn(|_| panic!("the human holds no managed policy"))
    }
}

fn team_port(state: &ServerState) -> impl ManagedAgentTeam {
    let services = AgentServices::new(&state.config, &state.shared);
    let registry = Arc::clone(&services.agents.registry);
    registry.register_agent(agent(ONE_GROUP_AGENT));
    registry.register_agent(agent(NO_GROUP_AGENT));
    ResolverAgentTeam {
        resolver: Arc::new(AgentAccessResolver {
            registry,
            grants: TeamGrants,
            targets: StoreTargets {
                store: services.store,
            },
            humans: TeamMembers,
        }),
    }
}

#[rstest]
#[case::unscoped(None, false, None, Some("blue"))]
#[case::empty(None, false, Some(&[][..]), None)]
#[case::scoped(None, false, Some(&["green"][..]), Some("green"))]
#[case::selected(Some("green"), true, None, Some("green"))]
#[case::implicit_fallback(Some("blue"), false, Some(&["green"][..]), Some("green"))]
#[case::explicit_denial(Some("blue"), true, Some(&["green"][..]), None)]
#[tokio::test]
async fn delegated_team_respects_scope_and_explicit_selection(
    #[case] selected: Option<&str>,
    #[case] explicit_team: bool,
    #[case] allowed: Option<&[&str]>,
    #[case] expected: Option<&str>,
) {
    let state = state_for(&empty_config());
    let request = Delegation {
        user_id: Some(String::from("member")),
        agent_id: String::from("agent-3"),
        selected_team: selected.map(str::to_owned),
        explicit_team,
        allowed_team_ids: allowed.map(|ids| ids.iter().map(|id| (*id).to_owned()).collect()),
    };
    let result = team_port(&state).resolve(request).await;
    if let Some(team) = expected {
        assert_eq!(result.unwrap().as_deref(), Some(team));
    } else {
        let denial = result.unwrap_err().into_proxy_exception();
        assert_eq!(denial.code, "403");
        assert_eq!(denial.message, AgentAccessError::TeamNotGranted.to_string());
    }
}

#[tokio::test]
async fn direct_grant_needs_no_team() {
    let state = state_for(&empty_config());
    let request = Delegation {
        user_id: Some(String::from("member")),
        agent_id: String::from("agent-4"),
        selected_team: None,
        explicit_team: false,
        allowed_team_ids: Some(BTreeSet::new()),
    };
    assert_eq!(team_port(&state).resolve(request).await.unwrap(), None);
}

#[tokio::test]
async fn delegated_team_keeps_policy_outage_status_and_detail() {
    let state = state_for(&empty_config());
    let request = Delegation {
        user_id: Some(String::from("unavailable")),
        agent_id: String::from("agent-3"),
        selected_team: None,
        explicit_team: false,
        allowed_team_ids: None,
    };
    let error = team_port(&state).resolve(request).await.unwrap_err();
    let failure = error.into_proxy_exception();
    assert_eq!(failure.code, "503");
    assert_eq!(failure.message, "Agent invocation policy is unavailable");
    assert_eq!(failure.error_type, "auth_error");
    assert_eq!(failure.param.as_deref(), Some("None"));
}

#[tokio::test]
async fn caller_auth_and_reads_follow_the_invoking_subject() {
    let state = state_for(&empty_config());
    let source = access(&state, &Arc::new(Groups::default()));
    let mut token = key();
    *request_identity(&mut token).caller = Some(AgentCaller {
        user_id: Some(String::from("user-1")),
        team_id: Some(String::from("team-1")),
    });
    let caller = source.caller_auth(&token).await.unwrap().unwrap();
    let subject = source_identity(&caller);
    assert_eq!(subject.user_id, Some("user-1"));
    assert_eq!(subject.team_id, Some("team-1"));
    let loaded = source.caller_team(&token).await.unwrap().unwrap();
    assert_eq!(loaded.team.fields.base.team_id, "team-1");

    *request_identity(&mut token).caller = Some(AgentCaller {
        user_id: Some(String::from("user-1")),
        team_id: None,
    });
    let user: LiteLLMUserTable = serde_json::from_str(r#"{"user_id":"user-1"}"#).unwrap();
    UserCache::write(state.shared.auth_cache.as_ref(), "user-1", &user, 60.0)
        .await
        .unwrap();
    assert!(source.caller_team(&token).await.unwrap().is_none());
    let found = source.caller_user(&token).await.unwrap().unwrap();
    assert_eq!(found.user_id, "user-1");
}

#[tokio::test]
async fn failed_caller_reads_keep_their_subject() {
    let state = state_for(&empty_config());
    let source = access(&state, &Arc::new(Groups::default()));
    let mut token = key();
    *request_identity(&mut token).caller = Some(AgentCaller {
        user_id: Some(String::from("user-2")),
        team_id: Some(String::from("team-2")),
    });
    assert!(matches!(
        source.caller_team(&token).await,
        Err(AgentCallerError::Team { team_id, .. }) if team_id == "team-2"
    ));
    assert!(matches!(
        source.caller_user(&token).await,
        Err(AgentCallerError::User { user_id, .. }) if user_id == "user-2"
    ));
}

struct BoundAgent;

#[async_trait]
impl AgentRecords for BoundAgent {
    async fn find_unique(&self, agent_id: &str) -> FindResult<AgentResponse> {
        assert_eq!(agent_id, "agent-1");
        Ok(Some(agent(
            r#"{
            "agent_id":"agent-1","agent_name":"bound","agent_card_params":{},
            "identity_managed":true,
            "identity":{
                "agent_id":"agent-1","provider":"microsoft_entra",
                "issuer":"issuer","tenant_id":"tenant","client_id":"client",
                "service_principal_id":"principal","revision":"revision-3"
            }
        }"#,
        )))
    }
}

#[tokio::test]
async fn resolve_reads_the_cached_binding_and_checks_its_policy() {
    let state = state_for(&empty_config());
    let cache = Arc::clone(&state.shared.auth_cache);
    ManagementObjectCache::write(
        cache.as_ref(),
        r#"agent_identity:["tenant", "client"]"#,
        &Json::Text(String::from("agent-1")),
        60.0,
    )
    .await;
    let identity = StoreAgentIdentity {
        store: Some(AgentIdentityStore {
            agents: Arc::new(BoundAgent),
            cache: Some(cache),
            ..unreachable_store()
        }),
    };
    let claims =
        verified_claims(r#"{"iss":"issuer","tid":"tenant","azp":"client","oid":"principal"}"#);
    let context = identity.resolve(&claims).await.unwrap().unwrap();
    assert_eq!(context.agent_id, "agent-1");
    assert_eq!(context.binding_revision.as_deref(), Some("revision-3"));
    let error = identity
        .resolve(&verified_claims(BOUND_CLAIMS))
        .await
        .unwrap_err();
    let AuthError::Identity(failure) = error else {
        panic!("missing subject must be an identity failure");
    };
    assert_eq!(failure.status, 403);
    assert_eq!(
        failure.message,
        "Entra token must identify its object subject"
    );
}

#[tokio::test]
async fn an_unbound_client_with_a_store_has_no_agent() {
    let identity = StoreAgentIdentity {
        store: Some(AgentIdentityStore {
            identities: Arc::new(MatchingBinding::default()),
            retired: None,
            ..unreachable_store()
        }),
    };
    let resolved = identity
        .resolve(&verified_claims(BOUND_CLAIMS))
        .await
        .unwrap();
    assert!(resolved.is_none());
}

#[tokio::test]
async fn failed_authentication_write_keeps_its_status_and_detail() {
    let identity = StoreAgentIdentity {
        store: Some(unreachable_store()),
    };
    let error = identity
        .record(&managed_agent(Some("revision-3")))
        .await
        .unwrap_err();
    let AuthError::Identity(failure) = error else {
        panic!("a failed write must be an identity failure");
    };
    assert_eq!(failure.status, 503);
    assert_eq!(
        failure.message,
        "Agent authentication could not be recorded"
    );
}

const DELEGATED_GRANTS: &str = r#"
    INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, agents)
        VALUES ('own', ARRAY['personal']), ('grant', ARRAY['shared']);
    INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by)
        VALUES ('limit', 0, 'test', 'test');
    INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, created_by, updated_by, models)
        VALUES ('capped', 'Capped', 'limit', 'test', 'test', ARRAY[]::text[]);
    INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles, object_permission_id, max_budget, organization_id)
        VALUES ('blue', '[{"user_id":"member","role":"user"}]', 'grant', NULL, NULL),
               ('absent', '[{"user_id":"other","role":"user"}]', 'grant', NULL, NULL),
               ('', '[{"user_id":"member","role":"user"}]', 'grant', NULL, NULL),
               ('litellm-dashboard', '[{"user_id":"member","role":"user"}]', 'grant', NULL, NULL),
               ('limited', '[{"user_id":"member","role":"user"}]', 'grant', 0, NULL),
               ('org-limited', '[{"user_id":"member","role":"user"}]', 'grant', NULL, 'capped');
    UPDATE "LiteLLM_TeamTable" SET spend = 10 WHERE team_id = 'limited';
    INSERT INTO "LiteLLM_UserTable" (user_id, object_permission_id, teams, models)
        VALUES ('member','own',ARRAY['missing','','absent','limited','org-limited','litellm-dashboard','blue','blue'],ARRAY[]::text[]);
"#;

fn delegation(agent_id: &str) -> Delegation {
    Delegation {
        user_id: Some(String::from("member")),
        agent_id: agent_id.to_owned(),
        selected_team: None,
        explicit_team: false,
        allowed_team_ids: None,
    }
}

#[tokio::test]
async fn jwt_slot_reloads_grants_and_roster_from_the_writer() {
    let database = AgentDatabase::start().await;
    database.run(DELEGATED_GRANTS).await;
    let stores = RoutedStores::writer_only(Arc::new(database.store()));
    let state = state_over(&empty_config(), Some(stores));
    let built = build(&state).unwrap();
    let backend = state.jwt_team_authorization.compose(&state, &built);
    let managed = &backend.services.managed;
    let team = managed.resolve(delegation("shared")).await.unwrap();
    assert_eq!(team.as_deref(), Some("blue"));
    let mut scoped = delegation("shared");
    scoped.allowed_team_ids = Some(BTreeSet::new());
    let denied = managed.resolve(scoped).await.unwrap_err();
    assert_eq!(denied.into_proxy_exception().code, "403");
    let own = managed.resolve(delegation("personal")).await.unwrap();
    assert_eq!(own, None);
    database.run(r#"UPDATE "LiteLLM_TeamTable" SET members_with_roles = '[]' WHERE team_id = 'blue';
        UPDATE "LiteLLM_ObjectPermissionTable" SET agents = '{}' WHERE object_permission_id = 'own';"#).await;
    let revoked = managed.resolve(delegation("shared")).await.unwrap_err();
    assert_eq!(revoked.into_proxy_exception().code, "403");
    let removed = managed.resolve(delegation("personal")).await.unwrap_err();
    assert_eq!(removed.into_proxy_exception().code, "403");
    database.run(r#"UPDATE "LiteLLM_UserTable" SET metadata = '{"scim_active":false}' WHERE user_id = 'member'"#).await;
    let disabled = managed.resolve(delegation("shared")).await.unwrap_err();
    let public = disabled.into_proxy_exception();
    assert_eq!(public.code, "401");
    assert_eq!(public.message, "Invalid or expired credential");
    database.close().await;
}

#[tokio::test]
async fn jwt_team_without_an_identity_store_fails_closed() {
    let state = state_for(&empty_config());
    let built = build(&state).unwrap();
    let backend = state.jwt_team_authorization.compose(&state, &built);
    let reads = SubjectReads::new(built.users, built.teams);
    assert!(!reads.has_database());
    assert_eq!(
        reads.user_by_id("member", true).await.unwrap_err(),
        ReadFault::Refused
    );
    assert_eq!(
        reads.object_permission("own", true).await.unwrap_err(),
        ReadFault::Refused
    );
    let error = backend
        .services
        .managed
        .resolve(delegation("shared"))
        .await
        .unwrap_err();
    let public = error.into_proxy_exception();
    assert_eq!(public.code, "500");
    assert_eq!(public.error_type, "internal_server_error");
}

#[tokio::test]
async fn fresh_permission_reads_replace_cached_grants() {
    let database = AgentDatabase::start().await;
    database.run(DELEGATED_GRANTS).await;
    let stores = RoutedStores::writer_only(Arc::new(database.store()));
    let state = state_over(&empty_config(), Some(stores));
    let built = build(&state).unwrap();
    let reads = SubjectReads::new(built.users, built.teams);
    let original = reads
        .object_permission("own", false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.agents.0, Some(vec![String::from("personal")]));
    database
        .run(r#"UPDATE "LiteLLM_ObjectPermissionTable" SET agents = '{}' WHERE object_permission_id = 'own'"#)
        .await;
    let cached = reads
        .object_permission("own", false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cached.agents.0, original.agents.0);
    let fresh = reads.object_permission("own", true).await.unwrap().unwrap();
    assert_eq!(fresh.agents.0, Some(Vec::new()));
    let refreshed = reads
        .object_permission("own", false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refreshed.agents.0, fresh.agents.0);
    assert_eq!(
        reads.object_permission("missing", true).await.unwrap_err(),
        ReadFault::Refused
    );
    database.close().await;
}

#[tokio::test]
async fn subject_sources_filter_teams_and_keep_personal_grants() {
    let database = AgentDatabase::start().await;
    database.run(DELEGATED_GRANTS).await;
    let stores = RoutedStores::writer_only(Arc::new(database.store()));
    let state = state_over(&empty_config(), Some(stores));
    let built = build(&state).unwrap();
    let services = AgentServices::new(&state.config, &state.shared);
    let resolver = services.delegated_access(&built.central, 10).unwrap();
    let humans = &resolver.humans;
    let subject = humans.reload_admitted_user("member", true).await.unwrap();
    assert!(source_identity(&subject).requires_fresh_policy);
    assert!(
        subject
            .request_quota_view()
            .source_team_rpm_limits
            .is_none()
    );
    let all = humans
        .admitted_subject_sources(&subject, None)
        .await
        .unwrap();
    let ids: Vec<_> = all.iter().map(|row| source_identity(row).team_id).collect();
    assert_eq!(ids, [None, Some("blue")]);
    let scoped = humans
        .admitted_subject_sources(&subject, Some(&BTreeSet::new()))
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(source_identity(scoped.first().unwrap()).team_id, None);
    let allowed = BTreeSet::from([String::from("blue")]);
    let selected = humans
        .admitted_subject_sources(&subject, Some(&allowed))
        .await
        .unwrap();
    assert_eq!(selected.len(), 2);
    database.close().await;
}

#[tokio::test]
async fn delegated_subjects_accept_only_user_credentials() {
    let database = AgentDatabase::start().await;
    database.run(DELEGATED_GRANTS).await;
    let stores = RoutedStores::writer_only(Arc::new(database.store()));
    let state = state_over(&empty_config(), Some(stores));
    let built = build(&state).unwrap();
    let services = AgentServices::new(&state.config, &state.shared);
    let resolver = services.delegated_access(&built.central, 10).unwrap();
    assert!(Arc::ptr_eq(&resolver.registry, &services.agents.registry));
    assert!(Arc::ptr_eq(
        &resolver.grants.grants,
        &services.grants.grants
    ));
    let humans = &resolver.humans;
    let subject = humans.reload_admitted_user("member", false).await.unwrap();
    assert!(!source_identity(&subject).requires_fresh_policy);
    let contexts = humans.effective_contexts(&subject).await.unwrap();
    assert_eq!(contexts.len(), 1);
    assert_eq!(
        source_identity(contexts.first().unwrap()).user_id,
        Some("member")
    );
    let key_error = humans
        .reload_admitted_key(&SecretString::from("unrelated"), true)
        .await
        .unwrap_err();
    assert_eq!(key_error.status(), 401);
    database.close().await;
}
