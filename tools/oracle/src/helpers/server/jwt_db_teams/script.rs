use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{
    StoreAnswer, TeamCache, TeamCacheError, TeamProvisioner, TeamSeed, TeamStore,
};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::membership_load::cache::MembershipCache;
use betterlite_auth::membership_load::error::MembershipReadFailure;
use betterlite_auth::membership_load::index::SharedMembershipIndex;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::membership_load::rows::TeamMembershipRows;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use tokio_util::task::TaskTracker;

use super::case::Scenario;

// the scripted rows and events the Rust side of the case reads, mirroring the Python fakes
pub(super) struct Script {
    teams: BTreeMap<String, JsonData>,
    memberships: BTreeMap<String, LiteLLMTeamMembership>,
    provisioned: BTreeMap<String, LiteLLMTeamTable>,
    events: Mutex<Vec<String>>,
}

impl Script {
    pub(super) fn new(scenario: &Scenario) -> Self {
        Self {
            teams: scenario.teams.clone(),
            memberships: scenario.memberships.clone(),
            provisioned: scenario.provisioned.clone(),
            events: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }
}

#[async_trait]
impl TeamCache for Script {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        Ok(None)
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
        _key: &str,
    ) -> Result<Option<AccessGroupTable>, TeamCacheError> {
        Ok(None)
    }

    async fn cache_access_group(
        &self,
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

#[async_trait]
impl TeamStore for Script {
    async fn find_team(&self, team_id: &str, _use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        self.record(format!("team {team_id}"));
        Ok(self.teams.get(team_id).cloned())
    }

    async fn find_by_alias(&self, team_alias: &str) -> StoreAnswer<Vec<JsonData>> {
        self.record(format!("alias {team_alias}"));
        Ok(Vec::new())
    }

    async fn find_access_group(
        &self,
        _access_group_id: &str,
        _use_writer: bool,
    ) -> StoreAnswer<Option<JsonData>> {
        Ok(None)
    }
}

#[async_trait]
impl TeamProvisioner for Script {
    async fn create(&self, seed: TeamSeed) -> Result<LiteLLMTeamTable, PortError> {
        self.record(format!("provision {}", seed.team_id));
        self.provisioned
            .get(&seed.team_id)
            .cloned()
            .ok_or_else(|| PortError::new("the scenario provisioned no team for the upsert"))
    }
}

#[async_trait]
impl ObjectPermissionStore for Script {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

#[async_trait]
impl ObjectPermissionCache for Script {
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
        0.0
    }
}

#[async_trait]
impl MembershipCache for Script {
    fn management_ttl(&self) -> f64 {
        0.0
    }

    async fn read(&self, _key: &str, _local_only: bool) -> Result<Option<Json>, AuthCacheError> {
        Ok(None)
    }

    async fn write_membership(
        &self,
        _key: &str,
        _membership: &LiteLLMTeamMembership,
        _ttl: Option<f64>,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }

    async fn write_absent(&self, _key: &str, _ttl: Option<f64>) -> Result<(), AuthCacheError> {
        Ok(())
    }
}

#[async_trait]
impl TeamMembershipRows for Script {
    async fn find_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipReadFailure> {
        self.record(format!("membership {user_id} {team_id}"));
        Ok(self
            .memberships
            .get(&format!("{user_id}:{team_id}"))
            .cloned())
    }
}

pub(super) fn lookup(script: &Arc<Script>, database: bool) -> TeamLookup {
    let cache: Arc<dyn TeamCache> = Arc::<Script>::clone(script);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<Script>::clone(script);
    let store: Arc<dyn TeamStore> = Arc::<Script>::clone(script);
    let reader: Arc<dyn ObjectPermissionStore> = Arc::<Script>::clone(script);
    let writer: Arc<dyn ObjectPermissionStore> = Arc::<Script>::clone(script);
    let provisioner: Arc<dyn TeamProvisioner> = Arc::<Script>::clone(script);
    TeamLookup {
        cache,
        permission_cache,
        database: database.then(|| TeamDatabase {
            store,
            permission_reader: Arc::clone(&reader),
            permission_writer: writer,
        }),
        provisioner: Some(provisioner),
        cadence: Arc::new(Cadence::new(1024, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}

pub(super) fn membership_lookup(script: &Arc<Script>, database: bool) -> MembershipLookup {
    let cache: Arc<dyn MembershipCache> = Arc::<Script>::clone(script);
    let rows: Option<Arc<dyn TeamMembershipRows>> = if database {
        Some(Arc::<Script>::clone(script))
    } else {
        None
    };
    MembershipLookup {
        cache,
        rows,
        index: Arc::new(SharedMembershipIndex::new(Arc::new(MembershipInflight::<
            MembershipLoad,
        >::default()))),
        tasks: TaskTracker::new(),
    }
}
