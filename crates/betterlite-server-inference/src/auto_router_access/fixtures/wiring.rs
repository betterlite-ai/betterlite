use std::future::pending;

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_org_lookup::ports::{OrgCache, OrgStore, StoreAnswer as OrgAnswer};
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_team_lookup::ports::{
    StoreAnswer as TeamAnswer, TeamCache, TeamCacheError, TeamStore, TeamStoreError,
};
use betterlite_auth::membership_load::cache::MembershipCache;
use betterlite_auth::membership_load::error::{MembershipLoadError, MembershipReadFailure};
use betterlite_auth::membership_load::rows::TeamMembershipRows;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_models::decisions::Json;

pub struct NoTeamCache;

#[async_trait]
impl TeamCache for NoTeamCache {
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

pub struct NoPermissions;

#[async_trait]
impl ObjectPermissionCache for NoPermissions {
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
        0.0_f64
    }
}

pub struct NoPermissionStore;

#[async_trait]
impl ObjectPermissionStore for NoPermissionStore {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TeamRead {
    #[default]
    Found,
    NotFound,
    Unavailable,
}

pub struct TeamStoreFake {
    pub row: Option<JsonData>,
    pub read: TeamRead,
}

#[async_trait]
impl TeamStore for TeamStoreFake {
    async fn find_team(&self, _team_id: &str, _use_writer: bool) -> TeamAnswer<Option<JsonData>> {
        match self.read {
            TeamRead::Found => Ok(self.row.clone()),
            TeamRead::NotFound => Ok(None),
            TeamRead::Unavailable => Err(TeamStoreError::Read(Box::new(
                AuthReadError::Repository(DbError::NoDbConnected),
            ))),
        }
    }

    async fn find_by_alias(&self, _team_alias: &str) -> TeamAnswer<Vec<JsonData>> {
        Ok(Vec::new())
    }

    async fn find_access_group(
        &self,
        _access_group_id: &str,
        _use_writer: bool,
    ) -> TeamAnswer<Option<JsonData>> {
        Ok(None)
    }
}

pub struct NoMembershipCache;

#[async_trait]
impl MembershipCache for NoMembershipCache {
    fn management_ttl(&self) -> f64 {
        0.0_f64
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MembershipRead {
    #[default]
    Found,
    Failed,
    Pending,
}

pub struct MembershipRowsFake {
    pub row: Option<LiteLLMTeamMembership>,
    pub read: MembershipRead,
}

#[async_trait]
impl TeamMembershipRows for MembershipRowsFake {
    async fn find_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipReadFailure> {
        match self.read {
            MembershipRead::Found => Ok(self.row.clone()),
            MembershipRead::Failed => Err(MembershipReadFailure::Access(Box::new(
                DbError::NoDbConnected,
            ))),
            MembershipRead::Pending => {
                pending::<()>().await;
                Ok(None)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObjectRead {
    #[default]
    Found,
    Organization,
    Project,
}

pub struct OrgStoreFake {
    pub organization: Option<String>,
    pub project: Option<String>,
    pub read: ObjectRead,
}

#[async_trait]
impl OrgStore for OrgStoreFake {
    async fn find_org(&self, _org_id: &str, _include_budget: bool) -> OrgAnswer<Option<String>> {
        if self.read == ObjectRead::Organization {
            return Err(Box::new(AuthReadError::Repository(DbError::NoDbConnected)));
        }
        Ok(self.organization.clone())
    }

    async fn find_by_alias(&self, _org_alias: &str) -> OrgAnswer<Vec<String>> {
        Ok(Vec::new())
    }

    async fn find_project(&self, _project_id: &str) -> OrgAnswer<Option<String>> {
        if self.read == ObjectRead::Project {
            return Err(Box::new(AuthReadError::Repository(DbError::NoDbConnected)));
        }
        Ok(self.project.clone())
    }
}

pub struct NoOrgCache;

#[async_trait]
impl OrgCache for NoOrgCache {
    async fn read_org(
        &self,
        _key: &str,
        _local_only: bool,
    ) -> Result<Option<OrganizationTable>, AuthCacheError> {
        Ok(None)
    }

    async fn write_org(
        &self,
        _key: &str,
        _org: &OrganizationTable,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }

    async fn read_project(&self, _key: &str) -> Result<Option<CachedProject>, AuthCacheError> {
        Ok(None)
    }

    async fn write_project(
        &self,
        _key: &str,
        _project: &CachedProject,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0_f64
    }
}
