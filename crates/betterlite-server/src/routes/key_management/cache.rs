use std::future::Future;

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_org_lookup::ports::OrgCache;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError,
};
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::auth_team_lookup::ports::{TeamCache, TeamCacheError};
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

use crate::access_group_sync::cache::AccessGroupCache;

type TeamRow = LiteLLMTeamTableCachedObj;
type TeamRead = Result<Option<TeamRow>, TeamCacheError>;
type GroupRead = Result<Option<AccessGroupTable>, TeamCacheError>;
type TeamWrite = Result<(), TeamCacheError>;
type OrgRead = Result<Option<OrganizationTable>, AuthCacheError>;
type ProjectRead = Result<Option<CachedProject>, AuthCacheError>;
type OrgWrite = Result<(), AuthCacheError>;

// The generate routes read every object straight from the writer, so no cache tier is consulted on their path.
pub(super) struct NoCache;

#[async_trait]
impl TeamCache for NoCache {
    async fn read_team(&self, _key: &str) -> TeamRead {
        Ok(None)
    }

    async fn write_team(&self, _key: &str, _team: &TeamRow, _ttl: f64) -> TeamWrite {
        Ok(())
    }

    async fn cache_team(&self, _team_id: &str, _team: &mut TeamRow) -> TeamWrite {
        Ok(())
    }

    async fn read_access_group(&self, _key: &str) -> GroupRead {
        Ok(None)
    }

    async fn cache_access_group(
        &self,
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> TeamWrite {
        Ok(())
    }
}

#[async_trait]
impl ObjectPermissionCache for NoCache {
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
impl OrgCache for NoCache {
    async fn read_org(&self, _key: &str, _local_only: bool) -> OrgRead {
        Ok(None)
    }

    async fn write_org(
        &self,
        _key: &str,
        _organization: &OrganizationTable,
        _ttl: f64,
    ) -> OrgWrite {
        Ok(())
    }

    async fn read_project(&self, _key: &str) -> ProjectRead {
        Ok(None)
    }

    async fn write_project(&self, _key: &str, _project: &CachedProject, _ttl: f64) -> OrgWrite {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0
    }
}

impl AccessGroupCache for NoCache {
    fn delete_access_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        std::future::ready(Ok(()))
    }
}
