use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::member_removal_identity::identity::MemberIdentity;
use betterlite_db::team_rows::member::Member;
use betterlite_server_base::key_fields::values::Amount;

use crate::team_request_contracts::bulk_members::TeamMemberBudgetPatch;

pub const TEAM_MEMBER_BUDGET_ID: &str = "team_member_budget_id";

// the request fields the helper removes once the budget row owns them
pub const TEAM_MEMBER_FIELDS: [&str; 4] = [
    "team_member_budget",
    "team_member_budget_duration",
    "team_member_rpm_limit",
    "team_member_tpm_limit",
];

// the four values new_team and update_team hand the helpers
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberBudgetLimits {
    pub team_member_budget: Option<Amount>,
    pub team_member_rpm_limit: Option<i64>,
    pub team_member_tpm_limit: Option<i64>,
    pub team_member_budget_duration: Option<String>,
}

// one column of a budget update that the caller sent, whether or not its value is null
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BudgetField {
    MaxBudget,
    RpmLimit,
    TpmLimit,
    BudgetDuration,
    BudgetResetAt,
}

impl BudgetField {
    #[must_use]
    pub const fn request_name(self) -> &'static str {
        match self {
            Self::MaxBudget => "max_budget",
            Self::RpmLimit => "rpm_limit",
            Self::TpmLimit => "tpm_limit",
            Self::BudgetDuration => "budget_duration",
            Self::BudgetResetAt => "budget_reset_at",
        }
    }
}

// new_budget's BudgetNewRequest, before B829 fills the reset window
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBudgetRequest {
    pub budget_id: String,
    pub max_budget: Option<Amount>,
    pub rpm_limit: Option<i64>,
    pub tpm_limit: Option<i64>,
    pub budget_duration: Option<String>,
}

// update_budget's BudgetNewRequest: a supplied field is written even when its value is null
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateBudgetRequest {
    pub budget_id: String,
    pub max_budget: Option<Amount>,
    pub rpm_limit: Option<i64>,
    pub tpm_limit: Option<i64>,
    pub budget_duration: Option<String>,
    pub budget_reset_at: Option<Timestamp>,
    pub supplied: BTreeSet<BudgetField>,
}

pub struct NewTeamMemberBudget<'request> {
    pub team_alias: Option<&'request str>,
    pub team_budget_duration: Option<&'request str>,
    pub limits: MemberBudgetLimits,
    pub supplied: &'request BTreeSet<String>,
}

pub struct UpsertTeamMemberBudget<'request> {
    pub team_alias: Option<&'request str>,
    pub team_budget_duration: Option<&'request str>,
    pub metadata: Option<&'request BTreeMap<String, JsonData>>,
    pub limits: MemberBudgetLimits,
    pub supplied: &'request BTreeSet<String>,
}

pub struct ClearTeamMemberBudget<'request> {
    pub metadata: Option<&'request BTreeMap<String, JsonData>>,
    pub supplied: &'request BTreeSet<String>,
}

// members_with_roles holds typed rows or raw JSON objects, depending on how the team was read
pub enum RosterMember<'member> {
    Typed(&'member Member),
    Raw(&'member MemberIdentity),
}

impl RosterMember<'_> {
    #[must_use]
    pub fn user_id(&self) -> Option<&str> {
        match self {
            Self::Typed(member) => member.base.user_id.as_deref(),
            Self::Raw(identity) => identity.user_id.as_deref(),
        }
    }
}

// one member's merge patch as the batch transaction applies it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberBudgetWrite {
    pub team_id: String,
    pub user_id: String,
    pub existing_budget_id: Option<String>,
    pub team_default_budget_id: Option<String>,
    pub shared_budget_ids: BTreeSet<String>,
    pub actor: String,
    pub patch: TeamMemberBudgetPatch,
}
