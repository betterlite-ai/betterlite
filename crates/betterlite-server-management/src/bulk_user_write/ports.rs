use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;

use super::contracts::{
    MembershipData, RosterData, TeamAssignment, TeamWrite, TeamsData, UserCreateData,
};
use super::error::BulkWriteError;

// _user_table: the user table actions _insert_users and _detach_failed_teams issue
#[async_trait]
pub trait UserTableActions: Send + Sync {
    async fn create_many(&self, payloads: &[UserCreateData]) -> Result<(), BulkWriteError>;

    async fn create(&self, payload: &UserCreateData) -> Result<(), BulkWriteError>;

    async fn find_user_ids(&self, user_ids: &[String]) -> Result<BTreeSet<String>, BulkWriteError>;

    async fn update_teams(&self, user_id: &str, teams: &TeamsData) -> Result<(), BulkWriteError>;
}

// _PrismaBudgetRecord: the budget row the member budget resolution reads back
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetRow {
    pub budget_id: String,
}

// _team_tx_db / _membership_tx_db: the actions inside one team transaction, in the order _write_team_roster issues them
#[async_trait]
pub trait RosterTransaction: Send + Sync {
    async fn lock_team(&self, team_id: &str) -> Result<(), BulkWriteError>;

    async fn locked_roster(&self, team_id: &str) -> Result<Option<Vec<Member>>, BulkWriteError>;

    async fn find_budget(&self, budget_id: &str) -> Result<Option<BudgetRow>, BulkWriteError>;

    async fn create_budget(
        &self,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BulkWriteError>;

    async fn insert_memberships(&self, rows: &[MembershipData]) -> Result<(), BulkWriteError>;

    async fn rewrite_roster(
        &self,
        team_id: &str,
        roster: &RosterData,
    ) -> Result<(), BulkWriteError>;
}

// B862's _resolve_member_budget_id, injected so this crate does not depend on the budget service
#[async_trait]
pub trait MemberBudgetResolver: Send + Sync {
    async fn resolve(
        &self,
        transaction: &dyn RosterTransaction,
        request: &NewMemberBudget<'_>,
    ) -> Result<Option<String>, BulkWriteError>;
}

// opens the team transaction and commits it before the write is returned
#[async_trait]
pub trait TeamRosterSession: Send + Sync {
    async fn write_team(
        &self,
        team: &LiteLLMTeamTable,
        members: &[TeamAssignment],
        budgets: &dyn MemberBudgetResolver,
    ) -> Result<TeamWrite, BulkWriteError>;
}

pub struct NewMemberBudget<'request> {
    pub max_budget_in_team: Option<Amount>,
    pub allowed_models: Option<&'request [String]>,
    pub budget_duration: Option<&'request str>,
    pub default_team_budget_id: Option<&'request str>,
}

// the seven per-model, MCP, tag, guardrail, policy and prompt overrides B893 folds into metadata
pub struct MetadataLimits<'row> {
    pub model_rpm_limit: Option<&'row BTreeMap<String, JsonData>>,
    pub model_tpm_limit: Option<&'row BTreeMap<String, JsonData>>,
    pub mcp_rpm_limit: Option<&'row BTreeMap<String, i64>>,
    pub tag_rpm_limit: Option<&'row BTreeMap<String, i64>>,
    pub guardrails: Option<&'row [String]>,
    pub policies: Option<&'row [String]>,
    pub prompts: Option<&'row [String]>,
}

// B893's metadata_json_with_limits with its B2304 callback encryption, injected from the wiring crate
pub trait MetadataFold: Send + Sync {
    fn metadata_json(
        &self,
        metadata: Option<&BTreeMap<String, JsonData>>,
        limits: MetadataLimits<'_>,
    ) -> Result<String, BulkWriteError>;
}

// B734's invalidate_team_member_spend_state, injected so this crate does not reach the auth cache
#[async_trait]
pub trait MemberSpendInvalidation: Send + Sync {
    async fn invalidate(&self, user_id: &str, team_id: &str) -> Result<(), BulkWriteError>;
}
