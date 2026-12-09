use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::key_spend_reset::record::{BudgetRelation, KeyRecord, UpdatedKey};

// a key row with the columns the reset reads; windows are the persisted JSON text a Json column hands back
pub fn key_record(
    spend: Option<Decimal>,
    max_budget: Option<Decimal>,
    team_id: Option<&str>,
    windows: Option<&str>,
    budget_max_budget: Option<Decimal>,
) -> KeyRecord {
    KeyRecord {
        spend,
        max_budget,
        team_id: team_id.map(str::to_owned),
        budget_limits: windows.map(|text| JsonData::String(text.to_owned())),
        litellm_budget_table: budget_max_budget.map(|max_budget| BudgetRelation {
            max_budget: Some(max_budget),
        }),
    }
}

// the update's returned row, whose two budget fields the response echoes
pub fn updated_key(max_budget: Option<Decimal>, budget_reset_at: Option<&str>) -> UpdatedKey {
    UpdatedKey {
        max_budget,
        budget_reset_at: budget_reset_at.map(str::to_owned),
    }
}

// the two LiteLLM_TeamTable fields the authorization reads, in the row's own JSON shape
#[derive(Serialize)]
struct TeamWire<'row> {
    team_id: &'row str,
    members_with_roles: Vec<MemberWire<'row>>,
}

#[derive(Serialize)]
struct MemberWire<'row> {
    user_id: &'row str,
    role: &'row str,
}

// a team row whose roster names its admins; is_team_admin matches on any admin entry
pub fn team_object(
    team_id: &str,
    admins: &[&str],
) -> Result<LiteLLMTeamTableCachedObj, serde_json::Error> {
    let wire = TeamWire {
        team_id,
        members_with_roles: admins
            .iter()
            .map(|admin| MemberWire {
                user_id: admin,
                role: "admin",
            })
            .collect(),
    };
    let text = serde_json::to_string(&wire)?;
    serde_json::from_str(&text)
}

// the persisted window array a Json column hands back, as the source stores json.dumps' text
pub fn windows_text(windows: &[BTreeMap<String, JsonData>]) -> Result<String, serde_json::Error> {
    serde_json::to_string(windows)
}
