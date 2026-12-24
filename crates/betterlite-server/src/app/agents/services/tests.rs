#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::agent_access::reads::TargetAgents as _;
use betterlite_auth::agent_access_groups::reads::AccessGroupReads as _;
use betterlite_auth::agent_caller::reads::CallerReads as _;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::agent_store::AgentIdentityStore;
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
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::a2a_chat::registry::A2aAgentLookup as _;

use super::a2a_lookup::RegistryA2aLookup;
use super::access_groups::ServerAccessGroupReads;
use super::callers::ServerCallerReads;
use super::targets::{StoreTargets, identity_store};
use crate::registry_read_through::resyncs::AgentResync;
use crate::registry_read_through::{RegistryReadThrough, Resync, ResyncError};
use crate::routes::tests::{empty_config, state_for};
use crate::server::shared_state::shared;
use crate::shared_ports::agents::{ProxyDbObjects, RegistryAgentSync};
use crate::state::ServerState;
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
        Arc::clone(&state.shared.bundled_catalog),
        state.shared.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    memory.db = Some(Arc::new(PostgresStore { pool: None }));
    memory
}

#[derive(Default)]
struct Groups {
    // the (access_group_id, use_writer) pairs the store was asked for
    store_reads: Mutex<Vec<(String, bool)>>,
    // the (team_id, use_writer) pairs the team store was asked for
    team_reads: Mutex<Vec<(String, bool)>>,
}

impl Groups {
    fn reads(&self) -> Vec<(String, bool)> {
        self.store_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn team_reads(&self) -> Vec<(String, bool)> {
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
    async fn find_team(&self, team_id: &str, writer: bool) -> StoreAnswer<Option<JsonData>> {
        self.team_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((team_id.to_owned(), writer));
        Ok(None)
    }
    async fn find_by_alias(&self, _alias: &str) -> StoreAnswer<Vec<JsonData>> {
        Ok(Vec::new())
    }
    async fn find_access_group(&self, id: &str, writer: bool) -> StoreAnswer<Option<JsonData>> {
        self.store_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id.to_owned(), writer));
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

type SharedReads = ServerAccessGroupReads<AgentResync<RegistryAgentSync, ProxyDbObjects>>;

// the shared registry and read-through, with no database behind the read-through
fn access_reads(state: &ServerState, groups: &Arc<Groups>) -> SharedReads {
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

fn caller_reads(state: &ServerState, groups: &Arc<Groups>) -> ServerCallerReads {
    let users = user_lookup(
        None,
        &state.shared.auth_cache,
        &state.end_user_identity.validation.settings,
        &state.shared.http.tracker,
    )
    .unwrap();
    ServerCallerReads {
        teams: team_lookup(groups),
        users,
    }
}

#[tokio::test]
async fn access_group_ids_find_the_agent_by_id_then_by_name() {
    let state = state_for(&empty_config());
    registered(&state, SUPPORT_AGENT);
    registered(&state, PLAIN_AGENT);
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
    assert!(store.cache.is_some());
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
