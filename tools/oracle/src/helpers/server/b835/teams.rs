use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::member_router_writes::fixtures::{TeamSpec, team};
use betterlite_server_management::model_write_fields::teams::TeamRows;
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_models::store::{TeamModelStore, TeamModelStoreError};

use super::helper_failure;

pub(super) const MEMBER_TEAM: &str = "team-1";

pub(super) struct FakeTeams {
    teams: BTreeMap<String, LiteLLMTeamTable>,
}

impl FakeTeams {
    pub(super) fn new(member: bool) -> Result<Self, Box<HelperError>> {
        let mut teams = BTreeMap::new();
        if member {
            let spec = TeamSpec {
                team_id: MEMBER_TEAM,
                models: &[],
                members: &[],
                permissions: Some(&["/auto_router/manage"]),
                blocked: false,
                organization_id: None,
                aliases: &[],
            };
            let table =
                team(&spec).map_err(|error| helper_failure("Fixture", error.to_string()))?;
            teams.insert(MEMBER_TEAM.to_owned(), table);
        }
        Ok(Self { teams })
    }
}

#[async_trait]
impl TeamRows for FakeTeams {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        Ok(self.teams.get(team_id).cloned())
    }
}

pub(super) struct FakeTeamStore;

#[async_trait]
impl TeamModelStore for FakeTeamStore {
    async fn find_team(&self, _team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        Ok(None)
    }

    async fn append_models(
        &self,
        _team_id: &str,
        _models: &[String],
    ) -> Result<(), TeamModelStoreError> {
        Ok(())
    }

    async fn write(
        &self,
        _team_id: &str,
        _models: Option<&[String]>,
        _now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        Ok(None)
    }
}

pub(super) struct FakeCache;

#[async_trait]
impl TeamObjectCache for FakeCache {
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}

pub(super) struct NoOrgRoles;

#[async_trait]
impl OrgRoles for NoOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

pub(super) fn access() -> TeamAccess {
    TeamAccess {
        org_roles: Arc::new(NoOrgRoles),
    }
}
