use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::values::Amount;

use crate::budget_api::values::BudgetResetClock;
use crate::member_budget_patch::clone::clone_team_default_budget_for_member;
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::patch::{
    BUDGET_RESET_AT, BudgetPatch, list_value, money_value, reset_value,
};
use crate::member_budget_patch::ports::{BudgetTable, BudgetWriteTx, budget_table};

// The member-creation values that decide which budget a new team member is linked to.
pub struct NewMemberBudgetRequest<'a> {
    pub max_budget_in_team: Option<Amount>,
    pub allowed_models: Option<&'a [String]>,
    pub budget_duration: Option<&'a str>,
    pub default_team_budget_id: Option<&'a str>,
}

impl NewMemberBudgetRequest<'_> {
    // Explicit means max_budget_in_team is not None or allowed_models is not None: zero and [] still create.
    #[must_use]
    pub fn has_explicit_limit(&self) -> bool {
        self.max_budget_in_team.is_some() || self.allowed_models.is_some()
    }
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
        data.insert("allowed_models".to_owned(), list_value(models));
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
    let table = budget_table(repository, session);
    let explicit = request.has_explicit_limit();
    if let Some(default_id) = request.default_team_budget_id
        && !explicit
    {
        if request.budget_duration.is_none() {
            return Ok(table
                .find_unique(default_id)
                .await?
                .map(|_| default_id.to_owned()));
        }
        return clone_team_default_budget_for_member(
            table,
            default_id,
            actor,
            request.budget_duration,
            clock,
        )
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
