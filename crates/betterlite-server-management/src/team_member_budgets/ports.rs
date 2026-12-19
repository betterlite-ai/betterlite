use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use uuid::Uuid;

use crate::proxy_request_contracts::budget::BudgetNewRequest;

use super::error::TeamMemberBudgetError;
use super::input::MemberBudgetWrite;
use super::projection::BudgetLimits;

// the uuid hex both create paths put in the generated budget id
pub trait BudgetIdGenerator: Send + Sync {
    fn hex(&self) -> String;
}

pub struct UuidHex;

impl BudgetIdGenerator for UuidHex {
    fn hex(&self) -> String {
        Uuid::new_v4().simple().to_string()
    }
}

// B10151's team_default_budget_id: a string metadata id, empty included, means the team has one
pub trait TeamBudgetDefaults: Send + Sync {
    fn default_budget_id(&self, metadata: Option<&BTreeMap<String, JsonData>>) -> Option<String>;
}

// B829's new_budget and update_budget, reached through the route adapter that owns the caller
#[async_trait]
pub trait MemberBudgetWrites: Send + Sync {
    async fn new_budget(&self, request: BudgetNewRequest) -> Result<String, TeamMemberBudgetError>;

    async fn update_budget(
        &self,
        request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError>;
}

// TeamRepository over WriterPinnedClient, read before the batch transaction opens
#[async_trait]
pub trait MemberBudgetTeamSource: Send + Sync {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamMemberBudgetError>;
}

// _team_membership_db(prisma_client): the team's membership rows and the two backfill writes
#[async_trait]
pub trait TeamMembershipBackfill: Send + Sync {
    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamMemberBudgetError>;

    async fn create_missing(
        &self,
        team_id: &str,
        user_ids: &[String],
        budget_id: &str,
    ) -> Result<u64, TeamMemberBudgetError>;

    async fn heal_nulls(
        &self,
        team_id: &str,
        budget_id: &str,
    ) -> Result<u64, TeamMemberBudgetError>;
}

// prisma_client.tx(timeout=_BATCH_TX_TIMEOUT): the transaction the batch service drives
#[async_trait]
pub trait MemberBudgetTransactions: Send + Sync {
    async fn begin(&self) -> Result<Box<dyn MemberBudgetTransaction>, TeamMemberBudgetError>;
}

#[async_trait]
pub trait MemberBudgetTransaction: Send + Sync {
    async fn memberships(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamMemberBudgetError>;

    async fn shared_budget_ids(
        &self,
        budget_ids: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>, TeamMemberBudgetError>;

    async fn upsert_member(&self, write: &MemberBudgetWrite) -> Result<(), TeamMemberBudgetError>;

    async fn find_budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetLimits>, TeamMemberBudgetError>;

    async fn commit(&mut self) -> Result<(), TeamMemberBudgetError>;
}

// invalidate_team_member_spend_state, which owns the counter and its in-flight registry
#[async_trait]
pub trait MemberSpendInvalidation: Send + Sync {
    async fn invalidate(&self, user_id: &str, team_id: &str) -> Result<(), InvalidationError>;
}

pub struct MemberBudgetAuditEntry<'entry> {
    pub team_id: &'entry str,
    pub litellm_changed_by: Option<&'entry str>,
    pub caller: &'entry CallerIdentity,
    pub litellm_proxy_admin_name: Option<&'entry str>,
    pub before_value: &'entry str,
    pub after_value: &'entry str,
}

// B065's create_object_audit_log, awaited after the commit and never rolling it back
#[async_trait]
pub trait MemberBudgetAudit: Send + Sync {
    async fn record(&self, entry: MemberBudgetAuditEntry<'_>);
}
