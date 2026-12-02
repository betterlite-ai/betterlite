use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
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

// Request-local authorization reads bypass caching until the shared invalidation sources are installed.
pub(super) struct Uncached;

#[async_trait]
impl TeamCache for Uncached {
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
        _id: &str,
        _group: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

// These required cache writes all discard their input; keep their implementation in one template.
macro_rules! uncached_entities {
    ($($write:ident($row:ty)),+ $(,)?) => {
        #[async_trait]
        impl OrgCache for Uncached {
            async fn read_org(&self, _key: &str, _local_only: bool) -> Result<Option<OrganizationTable>, AuthCacheError> {
                Ok(None)
            }
            async fn read_project(&self, _key: &str) -> Result<Option<CachedProject>, AuthCacheError> {
                Ok(None)
            }
            $(async fn $write(&self, _key: &str, _row: &$row, _ttl: f64) -> Result<(), AuthCacheError> {
                Ok(())
            })+
            fn management_ttl(&self) -> f64 { 0.0 }
        }
    };
}

uncached_entities!(write_org(OrganizationTable), write_project(CachedProject));

#[async_trait]
impl ObjectPermissionCache for Uncached {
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
