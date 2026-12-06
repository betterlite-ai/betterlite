use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership, MembershipBudget};
use rust_decimal::Decimal;
use serde::Serialize;

// the two LiteLLM_TeamTable fields the reset reads, in the row's own JSON shape
#[derive(Serialize)]
struct TeamWire<'row> {
    team_id: &'row str,
    metadata: Option<&'row BTreeMap<String, JsonData>>,
}

// a team row with the metadata member tests seed; the caller's roster decides team admin access
pub fn team_object(
    team_id: &str,
    metadata: Option<&BTreeMap<String, JsonData>>,
) -> Result<LiteLLMTeamTableCachedObj, serde_json::Error> {
    let wire = TeamWire { team_id, metadata };
    let text = serde_json::to_string(&wire)?;
    Ok(serde_json::from_str(&text)?)
}

// the membership row as the spend include and the plain budget read hand it over
pub fn membership_object(
    user_id: &str,
    team_id: &str,
    spend: Option<Decimal>,
    budget_id: Option<&str>,
    max_budget: Option<Decimal>,
) -> LiteLLMTeamMembership {
    let budget = max_budget.map(|limit| {
        MembershipBudget::Base(LiteLLMBudgetTable {
            budget_id: budget_id.map(str::to_owned),
            soft_budget: None,
            max_budget: Some(limit),
            max_parallel_requests: None,
            tpm_limit: None,
            rpm_limit: None,
            tpd_limit: None,
            model_max_budget: None,
            budget_duration: None,
            allowed_models: None,
            temp_budget_increase: None,
            temp_budget_expiry: None,
        })
    });
    LiteLLMTeamMembership {
        user_id: user_id.to_owned(),
        team_id: team_id.to_owned(),
        budget_id: budget_id.map(str::to_owned),
        spend: Counter(spend),
        total_spend: Counter(Some(Decimal::ZERO)),
        litellm_budget_table: budget,
    }
}
