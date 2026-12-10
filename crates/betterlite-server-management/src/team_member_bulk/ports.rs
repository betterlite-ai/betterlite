use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::team_member_writes::error::MemberWriteError;

// bulk_team_member_add's updated_team is team_member_add's whole model dump, and the results match against its rows.
#[derive(Debug, Clone)]
pub struct AddedMembers {
    pub updated_team: BTreeMap<String, JsonData>,
    pub updated_users: Vec<BTreeMap<String, JsonData>>,
    pub updated_team_memberships: Vec<BTreeMap<String, JsonData>>,
}

// An all-users row: LiteLLM turns each user's id and email into a member with role "user".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserIdentity {
    pub user_id: String,
    pub user_email: Option<String>,
}

// The one delegated team_member_add call bulk addition makes, plus the all-users read that replaces its input.
#[async_trait]
pub trait BulkMemberAdd: Send + Sync {
    async fn all_users(&self) -> Result<Vec<UserIdentity>, MemberWriteError>;

    async fn add(
        &self,
        request: &TeamMemberAddRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<AddedMembers, MemberWriteError>;
}

// One team's member-permission column, as the merge and the page read see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamPermissionRow {
    pub team_id: String,
    pub team_member_permissions: Option<Vec<String>>,
}

// One team's merged list, ready for the batch commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamPermissionUpdate {
    pub team_id: String,
    pub permissions: Vec<String>,
}

// The permission routes' own statements: the exact table, one page of teams, and the batch write.
#[async_trait]
pub trait TeamPermissionTables: Send + Sync {
    async fn update_permissions(
        &self,
        team_id: &str,
        permissions: &[String],
    ) -> Result<Option<LiteLLMTeamTable>, MemberWriteError>;

    async fn by_ids(&self, team_ids: &[String])
    -> Result<Vec<TeamPermissionRow>, MemberWriteError>;

    async fn page_after(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TeamPermissionRow>, MemberWriteError>;

    async fn write_permissions(
        &self,
        updates: &[TeamPermissionUpdate],
    ) -> Result<(), MemberWriteError>;
}
