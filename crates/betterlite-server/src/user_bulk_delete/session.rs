use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use super::error::{BatchFailure, UserBatchError};
use super::rows::{OrganizationGrant, TeamMembershipRow};
use super::tables::UserBatchDeletion;
use crate::audit_events::identity::CallerIdentity;

// _OrgAdminFilter: the membership row that grants a caller an administered organization
#[derive(Debug, Clone, Copy)]
pub struct OrgAdminFilter<'caller> {
    pub user_id: &'caller str,
    pub user_role: &'static str,
}

// everything one batch transaction reads and writes, taken before it opens
pub struct BatchRequest<'request> {
    pub users: &'request [LiteLLMUserTable],
    pub teams_of: &'request BTreeMap<String, BTreeSet<String>>,
    pub caller: &'request CallerIdentity,
    pub changed_by: Option<&'request str>,
    pub jwt: &'request dyn JwtMappingSource,
}

// the reads outside the transaction and the transaction itself
#[async_trait]
pub trait UserBatchSession: Send + Sync {
    async fn org_admin_org_ids(
        &self,
        filter: &OrgAdminFilter<'_>,
    ) -> Result<Vec<String>, UserBatchError>;

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, UserBatchError>;

    async fn target_org_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<OrganizationGrant>, UserBatchError>;

    async fn team_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<TeamMembershipRow>, UserBatchError>;

    // a failure here means the transaction rolled back and no row was touched
    async fn delete_batch(
        &self,
        request: &BatchRequest<'_>,
    ) -> Result<UserBatchDeletion, BatchFailure>;
}
