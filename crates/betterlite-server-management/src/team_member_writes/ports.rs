use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::member_request_contracts::members::{TeamMemberAddRequest, TeamMemberUpdateRequest};
use crate::team_member_writes::error::MemberWriteError;

// _add_team_members_to_team's tuple once the updated row is decoded: the team, its users and their memberships.
#[derive(Debug)]
pub struct MemberAdditionResult {
    pub team: LiteLLMTeamTable,
    pub updated_users: Vec<LiteLLMUserTable>,
    pub updated_team_memberships: Vec<LiteLLMTeamMembership>,
}

// B734 delete_cache_team_object: the team object keyed by id and alias, both evicted before the user keys.
#[async_trait]
pub trait TeamCacheEviction: Send + Sync {
    async fn delete_team_object(&self, team_id: &str, team_alias: Option<&str>);
}

// B878 evict_and_broadcast over the sorted user ids the add touched.
#[async_trait]
pub trait UserCacheEviction: Send + Sync {
    async fn evict_users(&self, user_ids: &[String]);
}

// The locked addition transaction B10141 owns, behind a port so the route order is checked without a database.
#[async_trait]
pub trait MemberAddSession: Send + Sync {
    async fn add(
        &self,
        request: &TeamMemberAddRequest,
        team: &mut LiteLLMTeamTable,
        auth: &UserAPIKeyAuth,
    ) -> Result<MemberAdditionResult, MemberWriteError>;
}

// The roster as it was under the lock and as the role write leaves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChange {
    pub before_members: Vec<Member>,
    pub after_members: Vec<Member>,
}

// Everything one update transaction writes: the role first, then the member budget.
pub struct MemberUpdatePlan<'plan> {
    pub team_id: &'plan str,
    pub user_id: &'plan str,
    pub user_email: Option<&'plan str>,
    pub role: Option<MemberRole>,
    pub existing_budget_id: Option<&'plan str>,
    pub team_default_budget_id: Option<&'plan str>,
    pub provided: &'plan BTreeMap<String, JsonData>,
    pub actor: &'plan str,
}

// What the committed transaction leaves the endpoint to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberUpdateOutcome {
    pub role_change: Option<RoleChange>,
}

// The one transaction that holds the role rewrite and the member budget patch together.
#[async_trait]
pub trait MemberUpdateSession: Send + Sync {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, MemberWriteError>;

    async fn update(
        &self,
        plan: &MemberUpdatePlan<'_>,
        budget: &dyn MemberBudgetWrite,
    ) -> Result<MemberUpdateOutcome, MemberWriteError>;
}

// B862's member budget patch, applied inside the caller's transaction.
#[derive(Clone, Copy)]
pub struct MemberBudgetUpsert<'upsert> {
    pub team_id: &'upsert str,
    pub user_id: &'upsert str,
    pub existing_budget_id: Option<&'upsert str>,
    pub team_default_budget_id: Option<&'upsert str>,
    pub provided: &'upsert BTreeMap<String, JsonData>,
    pub actor: &'upsert str,
}

#[async_trait]
pub trait MemberBudgetWrite: Send + Sync {
    async fn upsert(
        &self,
        session: &DbSession<'_>,
        request: &MemberBudgetUpsert<'_>,
    ) -> Result<(), MemberWriteError>;
}

// The update request, its team id and the exact body fields the caller sent.
pub struct MemberUpdateInput<'input> {
    pub request: &'input TeamMemberUpdateRequest,
    pub team_id: Option<&'input str>,
    pub provided: &'input BTreeMap<String, JsonData>,
}

// B734's team-key deletion and B878's user-key broadcast, over the gateway's own invalidation handle.
#[async_trait]
impl TeamCacheEviction for AuthInvalidation {
    async fn delete_team_object(&self, team_id: &str, team_alias: Option<&str>) {
        self.delete_cache_team_object(team_id, team_alias).await;
    }
}

#[async_trait]
impl UserCacheEviction for AuthInvalidation {
    async fn evict_users(&self, user_ids: &[String]) {
        self.transport.evict_and_broadcast(user_ids, self).await;
    }
}
