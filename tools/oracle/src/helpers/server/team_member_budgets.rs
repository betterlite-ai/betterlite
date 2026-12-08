mod tests;

use std::collections::BTreeMap;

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
use betterlite_server_management::team_request_contracts::bulk_members::TeamMemberRef;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    StripSystemManagedMetadataKeys {
        metadata: Option<BTreeMap<String, JsonData>>,
    },
    ShouldCreateBudget(MemberBudgetLimits),
    RosterUserId {
        user_id: Option<String>,
        user_email: Option<String>,
        roster: Vec<Member>,
    },
    Result(MemberResultInput),
    LimitsAuditValue {
        memberships: Vec<LiteLLMTeamMembership>,
    },
}

#[derive(Debug, Deserialize)]
pub(crate) struct MemberResultInput {
    reference: TeamMemberRef,
    user_id: Option<String>,
    error: Option<String>,
    budgets: BTreeMap<String, BudgetLimits>,
    team_default_max_budget: Option<Amount>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::StripSystemManagedMetadataKeys { metadata } => strip(metadata.as_ref()),
            Input::ShouldCreateBudget(limits) => {
                Ok(serde_json::Value::Bool(should_create_budget(limits)))
            }
            Input::RosterUserId {
                user_id,
                user_email,
                roster,
            } => roster_identity(user_id.as_deref(), user_email.as_deref(), roster),
            Input::Result(input_value) => outcome(input_value),
            Input::LimitsAuditValue { memberships } => {
                let serialized = limits_audit_value(memberships).or_config_error()?;
                serde_json::from_str::<serde_json::Value>(&serialized).or_config_error()
            }
        }
    }
}

fn strip(metadata: Option<&BTreeMap<String, JsonData>>) -> HelperResult {
    let Some(entries) = metadata else {
        return Ok(serde_json::Value::Null);
    };
    let mut value = JsonData::Object(entries.clone());
    // ast-grep-ignore: no-long-names
    strip_system_managed_metadata_keys(&mut value);
    serde_json::to_value(value).or_config_error()
}

fn roster_identity(
    user_id: Option<&str>,
    user_email: Option<&str>,
    roster: &[Member],
) -> HelperResult {
    serde_json::to_value(roster_user_id(user_id, user_email, roster)).or_config_error()
}

fn outcome(input_value: &MemberResultInput) -> HelperResult {
    serde_json::to_value(result(
        &input_value.reference,
        input_value.user_id.as_deref(),
        input_value.error.as_deref(),
        &input_value.budgets,
        input_value.team_default_max_budget,
    ))
    .or_config_error()
}
