use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::values::Amount;

use crate::budget_api::values::BudgetResetClock;
use crate::member_budget_patch::clone::clone_default_budget;
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::patch::{BUDGET_RESET_AT, BudgetPatch, money_value, reset_value};
use crate::member_budget_patch::ports::{BudgetTable, BudgetWriteTx};

// The member-creation values that decide which budget a new team member is linked to.
pub struct NewMemberBudgetRequest<'request> {
    pub max_budget_in_team: Option<Amount>,
    pub allowed_models: Option<&'request [String]>,
    pub budget_duration: Option<&'request str>,
    pub default_team_budget_id: Option<&'request str>,
}

fn created_budget_data(
    request: &NewMemberBudgetRequest<'_>,
    actor: &str,
    clock: &BudgetResetClock<'_>,
) -> Result<BudgetPatch, MemberBudgetError> {
    let mut data = BudgetPatch::new();
    data.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
    data.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    if let Some(amount) = request.max_budget_in_team {
        data.insert("max_budget".to_owned(), money_value(amount));
    }
    if let Some(models) = request.allowed_models {
        data.insert(
            "allowed_models".to_owned(),
            JsonData::Array(models.iter().cloned().map(JsonData::String).collect()),
        );
    }
    if let Some(duration) = request.budget_duration {
        data.insert(
            "budget_duration".to_owned(),
            JsonData::String(duration.to_owned()),
        );
        data.insert(BUDGET_RESET_AT.to_owned(), reset_value(duration, clock)?);
    }
    Ok(data)
}

// _resolve_member_budget_id: share the team default, clone it for a lone duration, or create a private row.
pub async fn resolve_member_budget_id(
    repository: &dyn BudgetTable,
    session: Option<&dyn BudgetWriteTx>,
    request: &NewMemberBudgetRequest<'_>,
    actor: &str,
    clock: &BudgetResetClock<'_>,
) -> Result<Option<String>, MemberBudgetError> {
    let table: &dyn BudgetTable = session.map_or(repository, |transaction| transaction);
    // Explicit means max_budget_in_team is not None or allowed_models is not None: zero and [] still create.
    let explicit = request.max_budget_in_team.is_some() || request.allowed_models.is_some();
    if let Some(default_id) = request.default_team_budget_id
        && !explicit
    {
        if request.budget_duration.is_none() {
            return Ok(table
                .find_unique(default_id)
                .await?
                .map(|_| default_id.to_owned()));
        }
        return clone_default_budget(table, default_id, actor, request.budget_duration, clock)
            .await;
    }
    if !explicit && request.budget_duration.is_none() {
        return Ok(None);
    }
    let created = table
        .create(created_budget_data(request, actor, clock)?)
        .await?;
    Ok(Some(created.budget_id))
}
