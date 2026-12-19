use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError,
};
use betterlite_auth::auth_team_lookup::ports::{TeamCache, TeamCacheError};
use betterlite_auth::membership_load::cache::MembershipCache;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_models::decisions::Json;

// The database is the source of truth for these reads until the shared invalidation sources are installed.
#[derive(Debug, Default)]
pub(crate) struct Uncached;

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
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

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

#[async_trait]
impl MembershipCache for Uncached {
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
