use betterlite_db::budget_permission_rows::JsonData;

use crate::budget_api::values::BudgetResetClock;
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::patch::{
    BUDGET_RESET_AT, BudgetLimitValue, BudgetPatch, reset_value,
};
use crate::member_budget_patch::ports::BudgetTable;

// _CLONABLE_BUDGET_FIELDS: the configuration an admin sets, copied into the member's own row.
pub const CLONABLE_BUDGET_FIELDS: [&str; 8] = [
    "max_budget",
    "soft_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "model_max_budget",
    "budget_duration",
    "allowed_models",
];

// _clone_team_default_budget_for_member: a private copy of the team default, never the default itself.
pub async fn clone_team_default_budget_for_member(
    table: &dyn BudgetTable,
    default_team_budget_id: &str,
    actor: &str,
    budget_duration_override: Option<&str>,
    clock: &BudgetResetClock<'_>,
) -> Result<Option<String>, MemberBudgetError> {
    let Some(default_budget) = table.find_unique(default_team_budget_id).await? else {
        return Ok(None);
    };
    let values = default_budget.values();
    let mut create_data = BudgetPatch::new();
    create_data.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
    create_data.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    for field in CLONABLE_BUDGET_FIELDS {
        if let Some(value) = values.get(field)
            && value.is_set_budget_value()
        {
            create_data.insert(field.to_owned(), value.clone());
        }
    }
    if let Some(duration) = budget_duration_override {
        create_data.insert(
            "budget_duration".to_owned(),
            JsonData::String(duration.to_owned()),
        );
    }
    // the member's window starts at clone time; the default's own reset timestamp is never carried here
    if let Some(JsonData::String(duration)) = create_data.get("budget_duration").cloned()
        && !duration.is_empty()
    {
        create_data.insert(BUDGET_RESET_AT.to_owned(), reset_value(&duration, clock)?);
    }
    let created = table.create(create_data).await?;
    Ok(Some(created.budget_id))
}
