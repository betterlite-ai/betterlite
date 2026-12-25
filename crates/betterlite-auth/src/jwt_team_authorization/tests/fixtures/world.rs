#![cfg(test)]

use super::super::auth::auth_invalidation::registry::MembershipInflight;
use super::super::auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use super::super::auth::auth_team_lookup::ports::{
    StoreAnswer, TeamProvisioner, TeamSeed, TeamStore,
};
use super::super::auth::auth_user_lookup::cadence::{Cadence, WallClock};
use super::super::auth::auth_user_lookup::ports::PortError;
use super::super::auth::identity_grants::records::{
    IdentityLoadError, ResolvedIdentity, UserQuery,
};
use super::super::auth::jwt_provisioning::error::ProvisioningError;
use super::super::auth::jwt_provisioning::objects::{IdentityReader, OrgReader};
use super::super::auth::jwt_provisioning::ports::ProvisioningWrites;
use super::super::auth::jwt_team_authorization::error::AuthorizationError;
use super::super::auth::jwt_team_authorization::managed::{Delegation, ManagedAgentTeam};
use super::super::auth::membership_load::MembershipLookup;
use super::super::auth::membership_load::index::SharedMembershipIndex;
use super::super::auth::membership_load::load::MembershipLoad;
use super::super::auth::resolved_key::auth::UserAPIKeyAuth;
use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use deadpool_postgres::Pool;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio_util::task::TaskTracker;

#[derive(Clone)]
pub(crate) struct World {
    pub(crate) teams: BTreeMap<String, JsonData>,
    pub(crate) user: Option<LiteLLMUserTable>,
    pub(crate) grant: Option<String>,
    pub(crate) fail_second_read: bool,
    pub(crate) cache_failure_after: Option<usize>,
    pub(crate) events: Arc<Mutex<Vec<String>>>,
    pub(crate) delegations: Arc<Mutex<Vec<Delegation>>>,
    pub(crate) pool: Option<Pool>,
}
impl Default for World {
    fn default() -> Self {
        Self {
            teams: BTreeMap::from([
                (
                    String::from("a"),
                    serde_json::from_str(r#"{"team_id":"a","team_alias":"alias-a"}"#).unwrap(),
                ),
                (
                    String::from("b"),
                    serde_json::from_str(r#"{"team_id":"b"}"#).unwrap(),
                ),
                (
                    String::from("db"),
                    serde_json::from_str(r#"{"team_id":"db"}"#).unwrap(),
                ),
            ]),
            user: Some(
                serde_json::from_str(
                    r#"{"user_id":"canonical","teams":["db"],"user_email":"db@example.org"}"#,
                )
                .unwrap(),
            ),
            grant: None,
            fail_second_read: false,
            cache_failure_after: None,
            events: Arc::new(Mutex::new(Vec::new())),
            delegations: Arc::new(Mutex::new(Vec::new())),
            pool: None,
        }
    }
}
#[async_trait]
impl TeamStore for World {
    async fn find_team(&self, team_id: &str, use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        let mut events = self.events.lock().unwrap();
        let reads = events
            .iter()
            .filter(|event| event.starts_with("read:"))
            .count();
        events.push(format!("read:{team_id}:{use_writer}"));
        drop(events);
        Ok(if self.fail_second_read && reads > 0 {
            None
        } else {
            self.teams.get(team_id).cloned()
        })
    }
    async fn find_by_alias(&self, team_alias: &str) -> StoreAnswer<Vec<JsonData>> {
        Ok(if team_alias == "alias-a" {
            self.teams.get("a").cloned().into_iter().collect()
        } else {
            Vec::new()
        })
    }
    async fn find_access_group(&self, _id: &str, _writer: bool) -> StoreAnswer<Option<JsonData>> {
        Ok(None)
    }
}
#[async_trait]
impl TeamProvisioner for World {
    async fn create(&self, seed: TeamSeed) -> Result<LiteLLMTeamTable, PortError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("create:{}", seed.team_id));
        Ok(serde_json::from_str(&format!(r#"{{"team_id":"{}"}}"#, seed.team_id)).unwrap())
    }
}
#[async_trait]
impl IdentityReader for World {
    async fn read_identity(
        &self,
        query: &UserQuery,
        team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("identity:{}", query.upsert));
        if query.upsert
            && let Some(pool) = &self.pool
        {
            pool.get().await.unwrap().execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id) VALUES ($1) ON CONFLICT DO NOTHING"#, &[&query.user_id]).await.unwrap();
        }
        let effective_user_id = self
            .user
            .as_ref()
            .map(|user| user.user_id.clone())
            .or_else(|| query.user_id.clone());
        let membership = team_id
            .zip(effective_user_id.as_deref())
            .map(|(team, user)| member(user, team));
        Ok(ResolvedIdentity {
            user: self.user.clone(),
            membership,
            effective_user_id,
        })
    }
}
#[async_trait]
impl OrgReader for World {
    async fn by_id(&self, _id: &str) -> Result<Option<OrganizationTable>, ProvisioningError> {
        Ok(None)
    }
    async fn by_alias(&self, _alias: &str) -> Result<Option<OrganizationTable>, ProvisioningError> {
        Ok(Some(serde_json::from_str(r#"{"organization_id":"org","budget_id":"budget","created_by":"admin","updated_by":"admin"}"#).unwrap()))
    }
}
#[async_trait]
impl ProvisioningWrites for World {
    async fn update_user_role(&self, user_id: &str, role: &str) -> Result<(), ProvisioningError> {
        self.events.lock().unwrap().push(String::from("sync:role"));
        if let Some(pool) = &self.pool {
            pool.get()
                .await
                .unwrap()
                .execute(
                    r#"UPDATE "LiteLLM_UserTable" SET user_role=$2 WHERE user_id=$1"#,
                    &[&user_id, &role],
                )
                .await
                .unwrap();
        }
        Ok(())
    }
    async fn add_team_member(
        &self,
        _id: &str,
        team: &LiteLLMTeamTable,
        _principal: &UserAPIKeyAuth,
    ) -> Result<(), ProvisioningError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("map:{}", team.fields.base.team_id));
        Ok(())
    }
    async fn patch_team_membership(&self, _id: &str, _add: &[String], _remove: &[String]) {
        self.events.lock().unwrap().push(String::from("sync:teams"));
    }
}
#[async_trait]
impl ManagedAgentTeam for World {
    async fn resolve(&self, request: Delegation) -> Result<Option<String>, AuthorizationError> {
        self.delegations.lock().unwrap().push(request);
        Ok(self.grant.clone())
    }
}
pub(crate) fn member(user: &str, team: &str) -> LiteLLMTeamMembership {
    serde_json::from_str(&format!(r#"{{"user_id":"{user}","team_id":"{team}"}}"#)).unwrap()
}
pub(crate) fn lookups(world: &Arc<World>) -> (TeamLookup, MembershipLookup) {
    let teams = TeamLookup {
        cache: Arc::<World>::clone(world),
        permission_cache: Arc::<World>::clone(world),
        database: Some(TeamDatabase {
            store: Arc::<World>::clone(world),
            permission_reader: Arc::<World>::clone(world),
            permission_writer: Arc::<World>::clone(world),
        }),
        provisioner: Some(Arc::<World>::clone(world)),
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        in_memory_ttl: 0,
    };
    let memberships = MembershipLookup {
        cache: Arc::<World>::clone(world),
        rows: Some(Arc::<World>::clone(world)),
        index: Arc::new(SharedMembershipIndex::new(Arc::new(MembershipInflight::<
            MembershipLoad,
        >::default()))),
        tasks: TaskTracker::new(),
    };
    (teams, memberships)
}
