mod tests;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::team_member_budgets::input::MemberBudgetLimits;
use betterlite_server_management::team_member_budgets::projection::{
    BudgetLimits, limits_audit_value, result,
};
use betterlite_server_management::team_member_budgets::pure::{
    roster_user_id,
    should_create_budget,
    // ast-grep-ignore: no-long-names
    strip_system_managed_metadata_keys,
};
use betterlite_server_management::team_request_contracts::bulk_members::{
    TeamMemberBudgetPatch, TeamMemberRef,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    StripSystemManagedMetadataKeys {
        #[serde(default)]
        metadata: Option<BTreeMap<String, JsonData>>,
    },
    ShouldCreateBudget {
        #[serde(default)]
        team_member_budget: Option<Amount>,
        #[serde(default)]
        team_member_rpm_limit: Option<i64>,
        #[serde(default)]
        team_member_tpm_limit: Option<i64>,
        #[serde(default)]
        team_member_budget_duration: Option<String>,
    },
    RosterUserId {
        #[serde(default)]
        user_id: Option<String>,
        #[serde(default)]
        user_email: Option<String>,
        roster: Vec<Member>,
    },
    Result {
        patch: PatchInput,
        #[serde(default)]
        user_id: Option<String>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        budgets: BTreeMap<String, BudgetLimitsInput>,
        #[serde(default)]
        team_default_max_budget: Option<Amount>,
    },
    LimitsAuditValue {
        memberships: Vec<LiteLLMTeamMembership>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchInput {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_email: Option<String>,
    #[serde(default)]
    max_budget_in_team: Option<Amount>,
    #[serde(default)]
    tpm_limit: Option<i64>,
    #[serde(default)]
    rpm_limit: Option<i64>,
    #[serde(default)]
    budget_duration: Option<String>,
    #[serde(default)]
    allowed_models: Option<Vec<String>>,
}

impl PatchInput {
    fn to_patch(&self) -> TeamMemberBudgetPatch {
        TeamMemberBudgetPatch {
            reference: TeamMemberRef {
                user_id: self.user_id.clone(),
                user_email: self.user_email.clone(),
            },
            max_budget_in_team: self.max_budget_in_team,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
            budget_duration: self.budget_duration.clone(),
            allowed_models: self.allowed_models.clone(),
            supplied_fields: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetLimitsInput {
    #[serde(default)]
    budget_id: Option<String>,
    #[serde(default)]
    max_budget: Option<Amount>,
    #[serde(default)]
    tpm_limit: Option<i64>,
    #[serde(default)]
    rpm_limit: Option<i64>,
    #[serde(default)]
    budget_duration: Option<String>,
    #[serde(default)]
    allowed_models: Option<Vec<String>>,
}

impl BudgetLimitsInput {
    fn to_limits(&self) -> BudgetLimits {
        BudgetLimits {
            budget_id: self.budget_id.clone(),
            max_budget: self.max_budget,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
            budget_duration: self.budget_duration.clone(),
            budget_reset_at: None,
            allowed_models: self.allowed_models.clone(),
        }
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::StripSystemManagedMetadataKeys { metadata } => match metadata {
                None => Ok(serde_json::Value::Null),
                Some(entries) => {
                    let mut value = JsonData::Object(entries.clone());
                    // ast-grep-ignore: no-long-names
                    strip_system_managed_metadata_keys(&mut value);
                    serde_json::to_value(value).or_config_error()
                }
            },
            Input::ShouldCreateBudget {
                team_member_budget,
                team_member_rpm_limit,
                team_member_tpm_limit,
                team_member_budget_duration,
            } => {
                let limits = MemberBudgetLimits {
                    team_member_budget: *team_member_budget,
                    team_member_rpm_limit: *team_member_rpm_limit,
                    team_member_tpm_limit: *team_member_tpm_limit,
                    team_member_budget_duration: team_member_budget_duration.clone(),
                };
                Ok(serde_json::Value::Bool(should_create_budget(&limits)))
            }
            Input::RosterUserId {
                user_id,
                user_email,
                roster,
            } => serde_json::to_value(roster_user_id(
                user_id.as_deref(),
                user_email.as_deref(),
                roster,
            ))
            .or_config_error(),
            Input::Result {
                patch,
                user_id,
                error,
                budgets,
                team_default_max_budget,
            } => {
                let patch = patch.to_patch();
                let budgets: BTreeMap<String, BudgetLimits> = budgets
                    .iter()
                    .map(|(user_id, limits)| (user_id.clone(), limits.to_limits()))
                    .collect();
                let outcome = result(
                    &patch,
                    user_id.as_deref(),
                    error.as_deref(),
                    &budgets,
                    *team_default_max_budget,
                );
                serde_json::to_value(outcome).or_config_error()
            }
            Input::LimitsAuditValue { memberships } => {
                let value = limits_audit_value(memberships).or_config_error()?;
                serde_json::from_str::<serde_json::Value>(&value).or_config_error()
            }
        }
    }
}
