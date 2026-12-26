#![cfg(test)]

use super::super::auth::auth_cache::AuthCacheError;
use super::super::auth::auth_cache::payload::PayloadError;
use super::super::auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use super::super::auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use super::super::auth::auth_prefetch::permission::store::ObjectPermissionStore;
use super::super::auth::auth_team_lookup::ports::{TeamCache, TeamCacheError};
use super::super::auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use super::super::auth::jwt_provisioning::ports::EndUserRead;
use super::super::auth::membership_load::cache::MembershipCache;
use super::super::auth::membership_load::error::MembershipReadFailure;
use super::super::auth::membership_load::rows::TeamMembershipRows;
use super::world::{World, member};
use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_models::decisions::Json;

#[async_trait]
impl TeamCache for World {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        if self.cache_failure_after.is_some_and(|count| {
            self.events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| event.starts_with("read:"))
                .count()
                >= count
        }) {
            return Err(TeamCacheError::Cache(AuthCacheError::Payload(Box::new(
                PayloadError::Json(serde_json::from_str::<String>("{").unwrap_err()),
            ))));
        }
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
        _id: &str,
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
#[async_trait]
impl ObjectPermissionCache for World {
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
#[async_trait]
impl ObjectPermissionStore for World {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}
#[async_trait]
impl MembershipCache for World {
    async fn read(&self, _key: &str, _local: bool) -> Result<Option<Json>, AuthCacheError> {
        Ok(None)
    }
    async fn write_membership(
        &self,
        _key: &str,
        _row: &LiteLLMTeamMembership,
        _ttl: Option<f64>,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }
    async fn write_absent(&self, _key: &str, _ttl: Option<f64>) -> Result<(), AuthCacheError> {
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        0.0_f64
    }
}
#[async_trait]
impl TeamMembershipRows for World {
    async fn find_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipReadFailure> {
        Ok(Some(member(user_id, team_id)))
    }
}
#[async_trait]
impl UserCache for World {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }
    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        0.0_f64
    }
}
#[async_trait]
impl EndUserRead for World {
    async fn get_end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        Ok(Some(
            serde_json::from_str(r#"{"user_id":"end","blocked":false}"#).unwrap(),
        ))
    }
}
