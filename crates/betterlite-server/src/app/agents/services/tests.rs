#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::{ReadFault, UserReads};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::reads::{
    GrantSources as _, HumanSources as _, TargetAgents as _,
};
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::agent_access_groups::reads::AccessGroupReads as _;
use betterlite_auth::agent_caller::reads::CallerReads as _;
use betterlite_auth::agent_permission_handler::AgentGrantsApi;
use betterlite_auth::agent_permission_handler::error::GrantError;
use betterlite_auth::agent_permission_handler::reads::AgentTableReads as _;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{StoreAnswer, TeamCache, TeamCacheError, TeamStore};
use betterlite_auth::auth_user_lookup::cache::UserCache;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::identity::FailureCode;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::session_auth::own_grant_view;
use betterlite_auth::source_auth::source_identity;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::a2a_chat::registry::A2aAgentLookup as _;
use secrecy::SecretString;

use super::a2a_lookup::RegistryA2aLookup;
use super::access_groups::ServerAccessGroupReads;
use super::agent_table::ServerAgentTable;
use super::callers::{NoUserLookup, ServerCallerReads};
use super::grants::ServerGrantSources;
use super::targets::{StoreTargets, identity_store};
use super::{AgentServices, SharedAccessGroups};
use crate::registry_read_through::{RegistryReadThrough, Resync, ResyncError};
use crate::routes::tests::{auth_state, empty_config, state_for};
use crate::server::shared_state::shared;
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;
use crate::state::auth_key_lookup::tests as key_tests;
use crate::state::end_user_identity::user_lookup;
use crate::state::shared::Shared;

const SUPPORT_AGENT: &str = r#"{"agent_id": "agent-1", "agent_name": "support",
    "agent_card_params": {"url": "http://agent.example/a2a", "name": "support"},
    "litellm_params": {"api_key": "sk-agent", "temperature": 0.5},
    "access_group_ids": ["group-1", "group-2"]}"#;

const PLAIN_AGENT: &str = r#"{"agent_id": "agent-2", "agent_name": "plain", "agent_card_params": {"url": "http://plain.example"}}"#;

fn agent(wire: &str) -> AgentResponse {
    serde_json::from_str(wire).unwrap()
}

fn registered(state: &ServerState, wire: &str) {
    state.shared.agents.registry.register_agent(agent(wire));
}

fn object(wire: &str) -> Object {
    serde_json::from_str(wire).unwrap()
}

fn support_groups() -> Vec<String> {
    vec![String::from("group-1"), String::from("group-2")]
}

// a copy of the test server's shared parts with a database handle that never connects
fn shared_with_database(state: &ServerState) -> Shared {
    let mut memory = shared(
        Arc::clone(&state.shared.model_cost),
        state.shared.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    memory.db = Some(Arc::new(PostgresStore { pool: None }));
    memory
}

#[derive(Default)]
pub(crate) struct Groups {
    // the (access_group_id, use_writer) pairs the store was asked for
    store_reads: Mutex<Vec<(String, bool)>>,
    // the (team_id, use_writer) pairs the team store was asked for
    team_reads: Mutex<Vec<(String, bool)>>,
}

impl Groups {
    pub(crate) fn reads(&self) -> Vec<(String, bool)> {
        self.store_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn team_reads(&self) -> Vec<(String, bool)> {
        self.team_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TeamCache for Groups {
    async fn read_team(
        &self,
        key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        if key != "team_id:team-1" {
            return Ok(None);
        }
        Ok(Some(
            serde_json::from_str(r#"{"team_id": "team-1"}"#).unwrap(),
        ))
    }
    async fn write_team(
        &self,
        _key: &str,
        _team: &LiteLLMTeamTableCachedObj,
        _ttl: f64,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
    async fn cache_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
    async fn read_access_group(
        &self,
        key: &str,
    ) -> Result<Option<AccessGroupTable>, TeamCacheError> {
        assert_eq!(key, "access_group_id:group-1");
        let group = serde_json::from_str(
            r#"{"access_group_id": "group-1", "access_group_name": "cached", "access_agent_ids": ["agent-1"]}"#,
        )
        .unwrap();
        Ok(Some(group))
    }
    async fn cache_access_group(
        &self,
        _id: &str,
        _group: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

#[async_trait]
impl TeamStore for Groups {
    async fn find_team(&self, team_id: &str, use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        self.team_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((team_id.to_owned(), use_writer));
        Ok(None)
    }
    async fn find_by_alias(&self, _alias: &str) -> StoreAnswer<Vec<JsonData>> {
        Ok(Vec::new())
    }
    async fn find_access_group(
        &self,
        access_group_id: &str,
        use_writer: bool,
    ) -> StoreAnswer<Option<JsonData>> {
        self.store_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((access_group_id.to_owned(), use_writer));
        let row = serde_json::from_str(
            r#"{"access_group_id": "group-1", "access_group_name": "stored", "access_agent_ids": ["agent-2"]}"#,
        )
        .unwrap();
        Ok(Some(row))
    }
}

#[async_trait]
impl ObjectPermissionCache for Groups {
    async fn read(&self, _key: &str) -> PermissionAnswer {
        Ok(None)
    }
    async fn write(
        &self,
        _key: &str,
        _permission: &LiteLLMObjectPermissionTable,
        _ttl: f64,
    ) -> Result<(), PermissionCacheError> {
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        60.0
    }
}

#[async_trait]
impl ObjectPermissionStore for Groups {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

fn team_lookup(groups: &Arc<Groups>) -> Arc<TeamLookup> {
    let cache: Arc<dyn TeamCache> = Arc::<Groups>::clone(groups);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<Groups>::clone(groups);
    let store: Arc<dyn TeamStore> = Arc::<Groups>::clone(groups);
    let reader: Arc<dyn ObjectPermissionStore> = Arc::<Groups>::clone(groups);
    let writer: Arc<dyn ObjectPermissionStore> = Arc::<Groups>::clone(groups);
    Arc::new(TeamLookup {
        cache,
        permission_cache,
        database: Some(TeamDatabase {
            store,
            permission_reader: reader,
            permission_writer: writer,
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(16, Arc::new(WallClock))),
        in_memory_ttl: 60,
    })
}

// the read-through's resync: it registers the agent it holds, answers true and counts its calls
struct LoadingResync {
    registry: Arc<AgentRegistry>,
    agent: Option<AgentResponse>,
    calls: Arc<AtomicUsize>,
}

impl Resync for LoadingResync {
    fn resync(&self, _key: &str) -> impl Future<Output = Result<bool, ResyncError>> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(loaded) = self.agent.clone() {
            self.registry.register_agent(loaded);
        }
        ready(Ok(true))
    }
}

// the shared registry and read-through, with no database behind the read-through
pub(crate) fn access_reads(state: &ServerState, groups: &Arc<Groups>) -> SharedAccessGroups {
    ServerAccessGroupReads {
        registry: Arc::clone(&state.shared.agents.registry),
        read_through: Arc::clone(&state.shared.agents.read_through),
        has_database: state.shared.db.is_some(),
        teams: team_lookup(groups),
    }
}

fn loading_reads(
    state: &ServerState,
    loaded: Option<AgentResponse>,
    calls: &Arc<AtomicUsize>,
) -> ServerAccessGroupReads<LoadingResync> {
    let registry = Arc::clone(&state.shared.agents.registry);
    let resync = LoadingResync {
        registry: Arc::clone(&registry),
        agent: loaded,
        calls: Arc::clone(calls),
    };
    ServerAccessGroupReads {
        registry,
        read_through: Arc::new(RegistryReadThrough::new(resync)),
        has_database: true,
        teams: team_lookup(&Arc::new(Groups::default())),
    }
}

pub(crate) fn caller_reads(state: &ServerState, groups: &Arc<Groups>) -> ServerCallerReads {
    let shared = &state.shared;
    let settings = &state.end_user_identity.validation.settings;
    let users = user_lookup(None, &shared.auth_cache, settings, &shared.http.tracker);
    let teams = team_lookup(groups);
    ServerCallerReads::new(teams, users)
}

#[tokio::test]
async fn access_group_ids_find_the_agent_by_id_then_by_name() {
    let state = state_for(&empty_config());
    registered(&state, SUPPORT_AGENT);
    registered(&state, PLAIN_AGENT);
    registered(
        &state,
        r#"{"agent_id":"other","agent_name":"agent-1","agent_card_params":{},"access_group_ids":["wrong"]}"#,
    );
    let reads = access_reads(&state, &Arc::new(Groups::default()));
    assert_eq!(
        reads.agent_access_group_ids("agent-1").await,
        support_groups()
    );
    assert_eq!(
        reads.agent_access_group_ids("support").await,
        support_groups()
    );
    assert!(reads.agent_access_group_ids("plain").await.is_empty());
}

#[tokio::test]
async fn access_group_ids_of_an_unknown_agent_are_empty() {
    let state = state_for(&empty_config());
    registered(&state, SUPPORT_AGENT);
    let reads = access_reads(&state, &Arc::new(Groups::default()));
    // the read-through answers false without a database, so the agent stays unknown
    assert!(reads.agent_access_group_ids("ghost-agent").await.is_empty());
}

#[tokio::test]
async fn access_group_ids_look_again_after_the_read_through_loads_the_agent() {
    let state = state_for(&empty_config());
    let calls = Arc::new(AtomicUsize::new(0));
    let reads = loading_reads(&state, Some(agent(SUPPORT_AGENT)), &calls);
    assert_eq!(
        reads.agent_access_group_ids("support").await,
        support_groups()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // the agent is registered now, so the next lookup finds it without a resync
    assert_eq!(
        reads.agent_access_group_ids("agent-1").await,
        support_groups()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn access_group_ids_stay_empty_when_the_read_through_finds_nothing_new() {
    let state = state_for(&empty_config());
    let calls = Arc::new(AtomicUsize::new(0));
    let reads = loading_reads(&state, None, &calls);
    // a true answer only means look again; the agent is still not in the registry
    assert!(reads.agent_access_group_ids("ghost-agent").await.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn access_group_reads_the_cache_and_the_writer_by_the_check_db_only_flag() {
    let state = state_for(&empty_config());
    let groups = Arc::new(Groups::default());
    let reads = access_reads(&state, &groups);
    let cached = reads.access_group("group-1", false).await.unwrap();
    assert_eq!(cached.access_group_name, "cached");
    assert!(groups.reads().is_empty());
    let stored = reads.access_group("group-1", true).await.unwrap();
    assert_eq!(stored.access_group_name, "stored");
    assert_eq!(stored.access_agent_ids, vec![String::from("agent-2")]);
    assert_eq!(groups.reads(), vec![(String::from("group-1"), true)]);
}

#[tokio::test]
async fn access_group_reads_answer_has_database_from_the_shared_database() {
    let state = state_for(&empty_config());
    let groups = Arc::new(Groups::default());
    assert!(!access_reads(&state, &groups).has_database());
    let with_database = shared_with_database(&state);
    let reads = ServerAccessGroupReads {
        registry: Arc::clone(&with_database.agents.registry),
        read_through: Arc::clone(&with_database.agents.read_through),
        has_database: with_database.db.is_some(),
        teams: team_lookup(&groups),
    };
    assert!(reads.has_database());
}

#[tokio::test]
async fn callers_read_the_team_from_the_cache_then_the_reader_without_an_upsert() {
    let state = state_for(&empty_config());
    let groups = Arc::new(Groups::default());
    let reads = caller_reads(&state, &groups);
    let team = reads.team("team-1").await.unwrap();
    assert_eq!(team.team.fields.base.team_id, "team-1");
    assert!(groups.team_reads().is_empty());
    assert!(matches!(
        reads.team("team-2").await,
        Err(TeamLookupError::TeamNotFound { team_id }) if team_id == "team-2"
    ));
    assert_eq!(groups.team_reads(), vec![(String::from("team-2"), false)]);
}

#[tokio::test]
async fn callers_read_the_user_from_the_auth_cache_before_the_database() {
    let state = state_for(&empty_config());
    let reads = caller_reads(&state, &Arc::new(Groups::default()));
    let user: LiteLLMUserTable = serde_json::from_str(r#"{"user_id": "user-1"}"#).unwrap();
    UserCache::write(state.shared.auth_cache.as_ref(), "user-1", &user, 60.0)
        .await
        .unwrap();
    let found = reads.user("user-1").await.unwrap().unwrap();
    assert_eq!(found.user_id, "user-1");
    assert!(matches!(
        reads.user("user-2").await,
        Err(UserLookupError::NoDatabase)
    ));
}

#[tokio::test]
async fn callers_without_a_user_lookup_fail_the_user_read_instead_of_finding_no_user() {
    let reads = ServerCallerReads::new(team_lookup(&Arc::new(Groups::default())), None);
    let refused = UserReads::user_by_id(&reads, "user-1", true)
        .await
        .unwrap_err();
    assert_eq!(refused, ReadFault::Refused);
    assert!(matches!(
        reads.user("user-1").await,
        Err(UserLookupError::Unavailable(cause)) if cause.is::<NoUserLookup>()
    ));
}

#[tokio::test]
async fn targets_without_a_store_answer_no_agent() {
    let targets = StoreTargets { store: None };
    assert!(!targets.has_database());
    assert!(targets.agent("agent-1").await.unwrap().is_none());
}

#[tokio::test]
async fn targets_with_a_store_read_the_agent_row() {
    let targets = StoreTargets {
        store: Some(AgentIdentityStore::from_client(
            &PostgresStore { pool: None },
            None,
        )),
    };
    assert!(targets.has_database());
    // the handle never connects, so the row read fails as B4773's policy outage
    let failure = targets.agent("agent-1").await.unwrap_err();
    assert_eq!(failure.code, FailureCode::PolicyUnavailable);
    assert_eq!(failure.message, "Agent policy could not be loaded");
}

#[tokio::test]
async fn identity_store_exists_only_with_a_database() {
    let state = state_for(&empty_config());
    assert!(state.shared.db.is_none());
    assert!(identity_store(&state.shared).is_none());
    let with_database = shared_with_database(&state);
    let store = identity_store(&with_database).unwrap();
    let cache = store.cache.as_ref().unwrap();
    with_database
        .auth_cache
        .async_set(Some("binding"), &"agent-1", WriteOptions::default())
        .await
        .unwrap();
    let expected = with_database
        .auth_cache
        .async_get("binding", false)
        .await
        .unwrap();
    assert_eq!(cache.read("binding").await, Some(expected));
}

#[tokio::test]
async fn a2a_lookup_maps_the_agent_maps_by_name() {
    let state = state_for(&empty_config());
    registered(&state, SUPPORT_AGENT);
    registered(&state, PLAIN_AGENT);
    let lookup = RegistryA2aLookup {
        registry: Arc::clone(&state.shared.agents.registry),
    };
    let support = lookup.agent_by_name("support").unwrap();
    assert_eq!(
        support.agent_card_params,
        object(r#"{"name": "support", "url": "http://agent.example/a2a"}"#)
    );
    assert_eq!(
        support.litellm_params,
        object(r#"{"api_key": "sk-agent", "temperature": 0.5}"#)
    );
    let plain = lookup.agent_by_name("plain").unwrap();
    assert_eq!(
        plain.agent_card_params,
        object(r#"{"url": "http://plain.example"}"#)
    );
    assert!(plain.litellm_params.is_empty());
    assert!(lookup.agent_by_name("agent-1").is_none());
    assert!(lookup.agent_by_name("ghost-agent").is_none());
}

const GROUPED_AGENTS: &str = r#"INSERT INTO "LiteLLM_AgentsTable"
    (agent_id, agent_name, agent_card_params, agent_access_groups, created_by, updated_by)
    VALUES ('agent-1', 'one', '{}'::jsonb, ARRAY['g1', 'g2'], 'creator', 'creator'),
           ('agent-2', 'two', '{}'::jsonb, ARRAY['g2'], 'creator', 'creator'),
           ('agent-3', 'three', '{}'::jsonb, ARRAY['g3'], 'creator', 'creator')"#;

fn key(fields: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap()
}

fn ids(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

// B4779's AgentGrants as a script: each method records its name, the caller's user id and the strict flag
#[derive(Default)]
struct FakeGrants {
    calls: Mutex<Vec<String>>,
}

impl FakeGrants {
    fn answer(
        &self,
        method: &str,
        auth: Option<&UserAPIKeyAuth>,
        strict: bool,
    ) -> Result<AgentAccess, GrantError> {
        let user = auth
            .and_then(|caller| key_identity(caller).user_id)
            .unwrap_or_default();
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{method} {user} strict={strict}"));
        match user {
            "outage" => Err(GrantError::PolicyUnavailable(Box::new(GrantError::Lookup(
                String::from("down"),
            )))),
            "broken" => Err(GrantError::Lookup(String::from("down"))),
            _ => Ok(AgentAccess::Restricted(ids(&[method]))),
        }
    }

    fn asked(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl AgentGrantsApi for FakeGrants {
    fn get_allowed_agents_for_key(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, GrantError>> + Send {
        ready(self.answer("key", auth, strict))
    }

    fn get_allowed_agents_for_team(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, GrantError>> + Send {
        ready(self.answer("team", auth, strict))
    }

    fn resolve_key_team_agent_access(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, GrantError>> + Send {
        ready(self.answer("key_team", auth, strict))
    }

    fn agent_caller_access(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, GrantError>> + Send {
        ready(self.answer("caller", auth, strict))
    }

    fn agent_access_group_ceiling(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        strict: bool,
    ) -> impl Future<Output = Result<Option<BTreeSet<String>>, GrantError>> + Send {
        let ceiling = self
            .answer("ceiling", auth, strict)
            .map(|access| match access {
                AgentAccess::Restricted(granted) => Some(granted),
                AgentAccess::Unrestricted => None,
            });
        ready(ceiling)
    }

    fn agent_ids_for_groups(
        &self,
        _groups: &[String],
        _check_db_only: bool,
    ) -> impl Future<Output = Result<BTreeSet<String>, GrantError>> + Send {
        ready(Ok(BTreeSet::new()))
    }
}

fn grant_sources(
    state: &ServerState,
    fake: &Arc<FakeGrants>,
    groups: &Arc<Groups>,
) -> ServerGrantSources<FakeGrants, SharedAccessGroups> {
    let mut reads = access_reads(state, groups);
    // the ceilings read groups only when a database exists, and the fake store stands in for it
    reads.has_database = true;
    ServerGrantSources {
        grants: Arc::clone(fake),
        ceilings: Arc::new(AgentAccessGroups { reads }),
    }
}

#[tokio::test]
async fn grant_sources_forward_each_method_with_its_strict_flag() {
    let state = state_for(&empty_config());
    let fake = Arc::new(FakeGrants::default());
    let sources = grant_sources(&state, &fake, &Arc::new(Groups::default()));
    let caller = key(r#"{"user_id": "user-1"}"#);
    let key_team = sources.key_team_access(Some(&caller), false).await;
    assert_eq!(
        key_team.unwrap(),
        AgentAccess::Restricted(ids(&["key_team"]))
    );
    let own = sources.caller_access(Some(&caller), true).await;
    assert_eq!(own.unwrap(), AgentAccess::Restricted(ids(&["caller"])));
    let strict_key = sources.key_access_strict(&caller).await;
    assert_eq!(strict_key.unwrap(), AgentAccess::Restricted(ids(&["key"])));
    let ceiling = sources.access_group_ceiling(None, false).await;
    assert_eq!(ceiling.unwrap(), Some(ids(&["ceiling"])));
    assert_eq!(
        fake.asked(),
        [
            "key_team user-1 strict=false",
            "caller user-1 strict=true",
            "key user-1 strict=true",
            "ceiling  strict=false",
        ]
    );
}

#[tokio::test]
async fn grant_sources_keep_the_status_and_message_of_a_grant_failure() {
    let state = state_for(&empty_config());
    let fake = Arc::new(FakeGrants::default());
    let sources = grant_sources(&state, &fake, &Arc::new(Groups::default()));
    let outage = key(r#"{"user_id": "outage"}"#);
    let unavailable = sources.key_access_strict(&outage).await.unwrap_err();
    assert!(matches!(unavailable, AgentAccessError::PolicyUnavailable));
    assert_eq!(unavailable.status(), 503);
    assert_eq!(
        unavailable.to_string(),
        "Agent invocation policy is unavailable"
    );
    let broken = key(r#"{"user_id": "broken"}"#);
    let failed = sources
        .caller_access(Some(&broken), false)
        .await
        .unwrap_err();
    assert_eq!(failed.status(), 500);
    assert_eq!(failed.to_string(), "agent grant lookup failed: down");
}

#[tokio::test]
async fn managed_ceilings_read_the_record_groups_from_the_writer() {
    let state = state_for(&empty_config());
    let groups = Arc::new(Groups::default());
    let sources = grant_sources(&state, &Arc::new(FakeGrants::default()), &groups);
    assert!(
        sources
            .managed_ceilings("agent-1", &[])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(groups.reads().is_empty());
    let record = vec![String::from("group-1")];
    let ceilings = sources.managed_ceilings("agent-1", &record).await.unwrap();
    assert_eq!(ceilings, vec![ids(&["agent-2"])]);
    assert_eq!(groups.reads(), vec![(String::from("group-1"), true)]);
}

#[tokio::test]
async fn agent_table_without_a_database_reads_nothing() {
    let table = ServerAgentTable { database: None };
    assert!(!table.has_database());
    let groups = vec![String::from("g1")];
    let found = table.agent_ids_with_access_groups(&groups, false).await;
    assert!(found.unwrap().is_empty());
}

#[tokio::test]
async fn agent_table_finds_the_agents_whose_groups_overlap() {
    let database = AgentDatabase::start().await;
    database.run(GROUPED_AGENTS).await;
    let table = ServerAgentTable {
        database: Some(Arc::new(database.store())),
    };
    assert!(table.has_database());
    let groups = vec![String::from("g1"), String::from("g3")];
    let mut found = table
        .agent_ids_with_access_groups(&groups, true)
        .await
        .unwrap();
    found.sort();
    assert_eq!(found, ["agent-1", "agent-3"]);
    let none = vec![String::from("g9")];
    let missing = table.agent_ids_with_access_groups(&none, false).await;
    assert!(missing.unwrap().is_empty());
    database.close().await;
}

#[tokio::test]
async fn agent_services_share_the_one_registry_and_read_through() {
    let state = state_for(&empty_config());
    let first = AgentServices::new(&state.config, &state.shared);
    let second = AgentServices::new(&state.config, &state.shared);
    assert!(Arc::ptr_eq(&first.agents, &second.agents));
    assert!(Arc::ptr_eq(&first.agents, &state.shared.agents));
    let reads = &first.access_groups;
    assert!(Arc::ptr_eq(&reads.registry, &state.shared.agents.registry));
    assert!(Arc::ptr_eq(
        &reads.read_through,
        &state.shared.agents.read_through
    ));
    assert!(Arc::ptr_eq(&reads.teams, &first.callers.teams));
    let ceilings = &first.grants.ceilings.reads;
    assert!(Arc::ptr_eq(&ceilings.read_through, &reads.read_through));
    assert!(first.store.is_none());
    assert!(!reads.has_database);
}

#[tokio::test]
async fn agent_services_build_the_identity_store_only_with_a_database() {
    let state = state_for(&empty_config());
    let with_database = shared_with_database(&state);
    let services = AgentServices::new(&state.config, &with_database);
    assert!(services.store.is_some());
    assert!(services.access_groups.has_database);
    assert!(Arc::ptr_eq(&services.agents, &with_database.agents));
}

#[tokio::test]
async fn resolver_shares_registry_grants_and_store() {
    let state = state_for(&empty_config());
    let shared = shared_with_database(&state);
    let services = AgentServices::new(&state.config, &shared);
    let cloned = services.clone();
    assert!(Arc::ptr_eq(&services.access, &cloned.access));
    let access = &cloned.access;
    assert!(Arc::ptr_eq(&access.registry, &shared.agents.registry));
    assert!(Arc::ptr_eq(&access.grants.grants, &services.grants.grants));
    assert!(Arc::ptr_eq(
        &access.grants.ceilings,
        &services.grants.ceilings
    ));
    assert!(Arc::ptr_eq(
        &access.targets.store.as_ref().unwrap().agents,
        &services.store.as_ref().unwrap().agents
    ));
    let offline = AgentServices::new(&state.config, &state.shared);
    assert!(!offline.access.targets.has_database());
}

#[tokio::test]
async fn human_reloads_keep_the_database_error_and_recognize_the_master_hash() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master-test"));
    let state = state_for(&config);
    let services = AgentServices::new(&config, &state.shared);
    let humans = &services.access.humans;
    let refused = UserReads::object_permission(&services.callers, "own", false)
        .await
        .unwrap_err();
    assert_eq!(refused, ReadFault::Refused);
    let master = SecretString::from(hash_token("sk-master-test"));
    let admin = humans.reload_admitted_key(&master, true).await.unwrap();
    assert!(own_grant_view(&admin).has_admin_view);
    assert_eq!(key_identity(&admin).user_id, Some("default_user_id"));
    let other = SecretString::from(hash_token("sk-other"));
    let denied = humans.reload_admitted_key(&other, false).await.unwrap_err();
    assert_eq!(denied.status(), 500);
    assert_eq!(
        denied.to_string(),
        "Server misconfigured: no database connection"
    );
    let user = humans
        .reload_admitted_user("person", true)
        .await
        .unwrap_err();
    assert_eq!(user.status(), 500);
    assert_eq!(user.to_string(), denied.to_string());
}

#[tokio::test]
async fn key_reload_only_uses_the_cached_key_when_allowed() {
    let fixture = key_tests::database().await;
    let state = auth_state(&key_tests::config(Some(&fixture.options.url)));
    let shared = &state.shared;
    let services = AgentServices::new(&state.config, shared);
    let humans = &services.access.humans;
    let digest = hash_token("sk-test-key");
    let fields = BTreeMap::from([("team_id", "cached-team")]);
    shared
        .auth_cache
        .async_set(Some(&digest), &fields, WriteOptions::default())
        .await
        .unwrap();
    let secret = SecretString::from(digest);
    let cached = humans.reload_admitted_key(&secret, false).await.unwrap();
    assert_eq!(source_identity(&cached).team_id, Some("cached-team"));
    let missing = humans.reload_admitted_key(&secret, true).await.unwrap_err();
    assert_eq!(missing.status(), 401);
    assert_eq!(missing.to_string(), "Invalid or expired credential");
    fixture.close_async().await.unwrap();
}

async fn cache_subject(shared: &Shared) {
    let user: LiteLLMUserTable = serde_json::from_str(
        r#"{"user_id":"person","teams":["first","second","other"],"object_permission_id":"own"}"#,
    )
    .unwrap();
    let cache = shared.auth_cache.as_ref();
    UserCache::write(cache, "person", &user, 60.0)
        .await
        .unwrap();
    let permission =
        serde_json::from_str(r#"{"object_permission_id":"own","agents":["agent-1"]}"#).unwrap();
    ObjectPermissionCache::write(cache, "object_permission_id:own", &permission, 60.0)
        .await
        .unwrap();
}

#[tokio::test]
async fn admitted_user_keeps_freshness_and_loads_the_permission() {
    let state = state_for(&empty_config());
    let database = AgentDatabase::start().await;
    let mut shared = shared_with_database(&state);
    shared.db = Some(Arc::new(database.store()));
    cache_subject(&shared).await;
    let services = AgentServices::new(&state.config, &shared);
    let humans = &services.access.humans;
    let cached = humans.reload_admitted_user("person", false).await.unwrap();
    assert!(key_identity(&cached).mcp_admitted_user_subject);
    assert!(!source_identity(&cached).requires_fresh_policy);
    assert!(own_grant_view(&cached).has_object_permission);
    assert_eq!(own_grant_view(&cached).object_permission_id, Some("own"));
    let denied = UserReads::object_permission(&services.callers, "own", true)
        .await
        .unwrap_err();
    assert_eq!(denied, ReadFault::Refused);
    let missing = humans
        .reload_admitted_user("person", true)
        .await
        .unwrap_err();
    assert_eq!(missing.status(), 401);
    assert_eq!(missing.to_string(), "Invalid or expired credential");
    database.run(r#"INSERT INTO "LiteLLM_UserTable" (user_id, teams, models) VALUES ('person','{}','{}')"#).await;
    let stored = humans.reload_admitted_user("person", true).await.unwrap();
    assert!(source_identity(&stored).requires_fresh_policy);
    assert_eq!(source_identity(&stored).user_id, Some("person"));
    assert!(!own_grant_view(&stored).has_object_permission);
    database.close().await;
}

async fn cache_teams(services: &AgentServices) {
    let cache = &services.callers.teams.cache;
    let first = serde_json::from_str(
        r#"{"team_id":"first","members_with_roles":[{"user_id":"person","role":"user"}]}"#,
    )
    .unwrap();
    let second = serde_json::from_str(
        r#"{"team_id":"second","members_with_roles":[{"user_id":"person","role":"admin"}]}"#,
    )
    .unwrap();
    let other = serde_json::from_str(r#"{"team_id":"other","members_with_roles":[]}"#).unwrap();
    cache
        .write_team("team_id:first", &first, 60.0)
        .await
        .unwrap();
    cache
        .write_team("team_id:second", &second, 60.0)
        .await
        .unwrap();
    cache
        .write_team("team_id:other", &other, 60.0)
        .await
        .unwrap();
}

#[tokio::test]
async fn human_sources_distinguish_all_no_and_selected_teams() {
    let state = state_for(&empty_config());
    let shared = shared_with_database(&state);
    cache_subject(&shared).await;
    let services = AgentServices::new(&state.config, &shared);
    cache_teams(&services).await;
    let humans = &services.access.humans;
    let user = humans.reload_admitted_user("person", false).await.unwrap();
    let all = humans.admitted_subject_sources(&user, None).await.unwrap();
    assert_eq!(team_ids(&all), [None, Some("first"), Some("second")]);
    assert!(own_grant_view(all.first().unwrap()).has_object_permission);
    let own = humans
        .admitted_subject_sources(&user, Some(&BTreeSet::new()))
        .await
        .unwrap();
    assert_eq!(team_ids(&own), [None]);
    let selected = humans
        .admitted_subject_sources(&user, Some(&ids(&["second"])))
        .await
        .unwrap();
    assert_eq!(team_ids(&selected), [None, Some("second")]);
    assert!(!own_grant_view(selected.last().unwrap()).has_object_permission);
}

fn team_ids(contexts: &[UserAPIKeyAuth]) -> Vec<Option<&str>> {
    contexts
        .iter()
        .map(|auth| source_identity(auth).team_id)
        .collect()
}

#[tokio::test]
async fn effective_contexts_expand_dashboard_teams_then_append_the_admitted_user() {
    let state = state_for(&empty_config());
    let shared = shared_with_database(&state);
    cache_subject(&shared).await;
    let services = AgentServices::new(&state.config, &shared);
    let humans = &services.access.humans;
    let session = key(r#"{"user_id":"person","team_id":"litellm-dashboard"}"#);
    let contexts = humans.effective_contexts(&session).await.unwrap();
    assert_eq!(
        team_ids(&contexts),
        [Some("first"), Some("second"), Some("other"), None]
    );
    let admitted = contexts.last().unwrap();
    assert!(key_identity(admitted).mcp_admitted_user_subject);
    assert!(own_grant_view(admitted).has_object_permission);
    let ordinary = key(r#"{"user_id":"person","team_id":"ordinary"}"#);
    let plain = humans.effective_contexts(&ordinary).await.unwrap();
    assert_eq!(team_ids(&plain), [Some("ordinary")]);
}

#[tokio::test]
async fn roster_excludes_teams_over_budget() {
    let state = state_for(&empty_config());
    let shared = shared_with_database(&state);
    cache_subject(&shared).await;
    let services = AgentServices::new(&state.config, &shared);
    cache_teams(&services).await;
    let over = serde_json::from_str(r#"{"team_id":"first","members_with_roles":[{"user_id":"person","role":"user"}],"spend":2,"max_budget":1}"#).unwrap();
    services
        .callers
        .teams
        .cache
        .write_team("team_id:first", &over, 60.0)
        .await
        .unwrap();
    let humans = &services.access.humans;
    let admitted = humans.reload_admitted_user("person", false).await.unwrap();
    let sources = humans
        .admitted_subject_sources(&admitted, None)
        .await
        .unwrap();
    assert_eq!(team_ids(&sources), [None, Some("second")]);
}

struct FailedResync;

impl Resync for FailedResync {
    fn resync(&self, key: &str) -> impl Future<Output = Result<bool, ResyncError>> + Send {
        assert_eq!(key, "broken");
        ready(Err(ResyncError::Failed {
            message: String::from("failed to refresh"),
        }))
    }
}

#[tokio::test]
async fn read_through_errors_leave_unknown_agents_without_groups() {
    let state = state_for(&empty_config());
    let reads = ServerAccessGroupReads {
        registry: Arc::clone(&state.shared.agents.registry),
        read_through: Arc::new(RegistryReadThrough::new(FailedResync)),
        has_database: true,
        teams: team_lookup(&Arc::new(Groups::default())),
    };
    assert!(reads.agent_access_group_ids("broken").await.is_empty());
}
