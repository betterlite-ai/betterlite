use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{
    LiteLLMBudgetTable, LiteLLMBudgetTableFull, Timestamp,
};
use betterlite_db::team_rows::membership::{LiteLLMTeamMembership, MembershipBudget};
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::key_policy_fields::{microsecond_precision, zulu_datetime};
use crate::team_request_contracts::bulk_members::{
    TeamMemberBudgetPatch, TeamMemberBudgetUpdateResult,
};
use crate::team_request_contracts::values::BudgetSource;

// the budget columns the result, the audit value and the batch writes read
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BudgetLimits {
    pub budget_id: Option<String>,
    pub max_budget: Option<Amount>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub budget_duration: Option<String>,
    pub budget_reset_at: Option<Timestamp>,
    pub allowed_models: Option<Vec<String>>,
}

impl BudgetLimits {
    #[must_use]
    pub fn from_table(table: &LiteLLMBudgetTable) -> Self {
        Self {
            budget_id: table.budget_id.clone(),
            max_budget: table.max_budget.map(Amount),
            tpm_limit: table.tpm_limit,
            rpm_limit: table.rpm_limit,
            budget_duration: table.budget_duration.clone(),
            budget_reset_at: None,
            // the budget columns are prisma scalar lists, which are never null
            allowed_models: Some(table.allowed_models.clone().unwrap_or_default()),
        }
    }

    #[must_use]
    pub fn from_full(full: &LiteLLMBudgetTableFull) -> Self {
        Self {
            budget_id: full.budget.budget_id.clone(),
            max_budget: full.budget.max_budget.map(Amount),
            tpm_limit: full.budget.tpm_limit,
            rpm_limit: full.budget.rpm_limit,
            budget_duration: full.budget.budget_duration.clone(),
            budget_reset_at: full.budget_reset_at,
            allowed_models: Some(full.budget.allowed_models.clone().unwrap_or_default()),
        }
    }

    #[must_use]
    pub fn from_membership(membership: &LiteLLMTeamMembership) -> Option<Self> {
        match membership.litellm_budget_table.as_ref()? {
            MembershipBudget::Full(full) => Some(Self::from_full(full)),
            MembershipBudget::Base(base) => Some(Self::from_table(base)),
        }
    }
}

// _result: request order kept, the resolved id on success and the limits in force after the write
#[must_use]
pub fn result(
    patch: &TeamMemberBudgetPatch,
    user_id: Option<&str>,
    error: Option<&str>,
    budgets: &BTreeMap<String, BudgetLimits>,
    team_default_max_budget: Option<Amount>,
) -> TeamMemberBudgetUpdateResult {
    let Some(resolved) = user_id.filter(|_resolved| error.is_none()) else {
        return failed_result(patch, error);
    };
    succeeded_result(
        patch,
        resolved,
        budgets.get(resolved),
        team_default_max_budget,
    )
}

fn failed_result(
    patch: &TeamMemberBudgetPatch,
    error: Option<&str>,
) -> TeamMemberBudgetUpdateResult {
    TeamMemberBudgetUpdateResult {
        user_id: patch.reference.user_id.clone(),
        user_email: patch.reference.user_email.clone(),
        success: false,
        error: Some(error.unwrap_or("User not found in team").to_owned()),
        budget_id: None,
        max_budget: None,
        max_budget_source: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        allowed_models: None,
    }
}

fn succeeded_result(
    patch: &TeamMemberBudgetPatch,
    resolved: &str,
    budget: Option<&BudgetLimits>,
    team_default_max_budget: Option<Amount>,
) -> TeamMemberBudgetUpdateResult {
    let own_max_budget = budget.and_then(|limits| limits.max_budget);
    let inherits = own_max_budget.is_none()
        && team_default_max_budget.is_some_and(|amount| amount.0 > Decimal::ZERO);
    let source = if inherits {
        Some(BudgetSource::TeamDefault)
    } else if own_max_budget.is_some() {
        Some(BudgetSource::Member)
    } else {
        None
    };
    TeamMemberBudgetUpdateResult {
        user_id: Some(resolved.to_owned()),
        user_email: patch.reference.user_email.clone(),
        success: true,
        error: None,
        budget_id: budget.and_then(|limits| limits.budget_id.clone()),
        max_budget: if inherits {
            team_default_max_budget
        } else {
            own_max_budget
        },
        max_budget_source: source,
        tpm_limit: budget.and_then(|limits| limits.tpm_limit),
        rpm_limit: budget.and_then(|limits| limits.rpm_limit),
        budget_duration: budget.and_then(|limits| limits.budget_duration.clone()),
        allowed_models: budget.and_then(|limits| limits.allowed_models.clone()),
    }
}

// _AuditedMemberBudget: one member's limits in the audit log's before and after values
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AuditedMemberBudget {
    pub user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_budget: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpm_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpm_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_duration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_reset_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_models: Option<Vec<String>>,
}

#[derive(Serialize)]
struct AuditedMemberBudgets {
    team_member_budgets: Vec<AuditedMemberBudget>,
}

// _audited_member_budget: the membership's budget_id survives a missing expanded budget row
#[must_use]
pub fn audited_member_budget(membership: &LiteLLMTeamMembership) -> AuditedMemberBudget {
    let Some(budget) = membership.litellm_budget_table.as_ref() else {
        return AuditedMemberBudget {
            user_id: membership.user_id.clone(),
            budget_id: membership.budget_id.clone(),
            max_budget: None,
            tpm_limit: None,
            rpm_limit: None,
            budget_duration: None,
            budget_reset_at: None,
            allowed_models: None,
        };
    };
    let table = match budget {
        MembershipBudget::Full(full) => &full.budget,
        MembershipBudget::Base(base) => base,
    };
    AuditedMemberBudget {
        user_id: membership.user_id.clone(),
        budget_id: membership.budget_id.clone(),
        max_budget: table.max_budget.map(Amount),
        tpm_limit: table.tpm_limit,
        rpm_limit: table.rpm_limit,
        budget_duration: table.budget_duration.clone(),
        budget_reset_at: match budget {
            MembershipBudget::Full(full) => full
                .budget_reset_at
                .map(|timestamp| zulu_datetime(microsecond_precision(timestamp.utc()))),
            MembershipBudget::Base(_base) => None,
        },
        allowed_models: Some(table.allowed_models.clone().unwrap_or_default()),
    }
}

// _limits_audit_value: sorted by user_id, null limits dropped, allowed_models order kept
pub fn limits_audit_value(
    memberships: &[LiteLLMTeamMembership],
) -> Result<String, PrivateJsonError> {
    let mut budgets: Vec<AuditedMemberBudget> =
        memberships.iter().map(audited_member_budget).collect();
    budgets.sort_by(|left, right| left.user_id.cmp(&right.user_id));
    safe_dumps(
        &AuditedMemberBudgets {
            team_member_budgets: budgets,
        },
        DEFAULT_MAX_RECURSE_DEPTH,
        None,
    )
}
