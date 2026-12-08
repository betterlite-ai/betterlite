use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::JsonData;

// ast-grep-ignore: no-long-names
use super::create::create_team_member_budget_table;
use super::error::TeamMemberBudgetError;
use super::input::{
    BudgetField, ClearTeamMemberBudget, MemberBudgetLimits, NewTeamMemberBudget,
    UpdateBudgetRequest, UpsertTeamMemberBudget,
};
use super::metadata::set_metadata_budget_id;
use super::ports::{BudgetIdGenerator, MemberBudgetWrites, TeamBudgetDefaults};
use super::pure::clean_team_member_fields;

fn empty_update(budget_id: String) -> UpdateBudgetRequest {
    UpdateBudgetRequest {
        budget_id,
        max_budget: None,
        rpm_limit: None,
        tpm_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        supplied: BTreeSet::new(),
    }
}

// a nonnull value and a field the request carried as null both reach update_budget
fn supplied_update(
    budget_id: String,
    limits: &MemberBudgetLimits,
    supplied: &BTreeSet<String>,
) -> UpdateBudgetRequest {
    let mut request = empty_update(budget_id);
    if limits.team_member_budget.is_some() || supplied.contains("team_member_budget") {
        request.max_budget = limits.team_member_budget;
        request.supplied.insert(BudgetField::MaxBudget);
    }
    if limits.team_member_rpm_limit.is_some() || supplied.contains("team_member_rpm_limit") {
        request.rpm_limit = limits.team_member_rpm_limit;
        request.supplied.insert(BudgetField::RpmLimit);
    }
    if limits.team_member_tpm_limit.is_some() || supplied.contains("team_member_tpm_limit") {
        request.tpm_limit = limits.team_member_tpm_limit;
        request.supplied.insert(BudgetField::TpmLimit);
    }
    let duration_supplied = supplied.contains("team_member_budget_duration");
    if limits.team_member_budget_duration.is_some() || duration_supplied {
        request.budget_duration = limits.team_member_budget_duration.clone();
        request.supplied.insert(BudgetField::BudgetDuration);
        if request.budget_duration.is_none() {
            request.supplied.insert(BudgetField::BudgetResetAt);
        }
    }
    request
}

// clear_team_member_budget_fields: only a named field is nulled, and only a string id is written
fn cleared_update(budget_id: String, supplied: &BTreeSet<String>) -> UpdateBudgetRequest {
    let mut request = empty_update(budget_id);
    if supplied.contains("team_member_budget") {
        request.supplied.insert(BudgetField::MaxBudget);
    }
    if supplied.contains("team_member_budget_duration") {
        request.supplied.insert(BudgetField::BudgetDuration);
        request.supplied.insert(BudgetField::BudgetResetAt);
    }
    if supplied.contains("team_member_rpm_limit") {
        request.supplied.insert(BudgetField::RpmLimit);
    }
    if supplied.contains("team_member_tpm_limit") {
        request.supplied.insert(BudgetField::TpmLimit);
    }
    request
}

// ast-grep-ignore: no-long-names
pub async fn upsert_team_member_budget_table(
    writes: &dyn MemberBudgetWrites,
    defaults: &dyn TeamBudgetDefaults,
    ids: &dyn BudgetIdGenerator,
    updated_kv: &mut BTreeMap<String, JsonData>,
    request: UpsertTeamMemberBudget<'_>,
) -> Result<(), TeamMemberBudgetError> {
    match defaults.default_budget_id(request.metadata) {
        Some(budget_id) => {
            let update = supplied_update(budget_id, &request.limits, request.supplied);
            let written = writes.update_budget(update).await?;
            tracing::info!(budget_id = %written, "Updated team member budget table");
            set_metadata_budget_id(updated_kv, &written)?;
        }
        None => {
            let create = NewTeamMemberBudget {
                team_alias: request.team_alias,
                team_budget_duration: request.team_budget_duration,
                limits: request.limits,
                supplied: request.supplied,
            };
            // ast-grep-ignore: no-long-names
            create_team_member_budget_table(writes, ids, updated_kv, create).await?;
        }
    }
    clean_team_member_fields(updated_kv);
    Ok(())
}

// ast-grep-ignore: no-long-names
pub async fn clear_team_member_budget_fields(
    writes: &dyn MemberBudgetWrites,
    defaults: &dyn TeamBudgetDefaults,
    updated_kv: &mut BTreeMap<String, JsonData>,
    request: ClearTeamMemberBudget<'_>,
) -> Result<(), TeamMemberBudgetError> {
    if let Some(budget_id) = defaults.default_budget_id(request.metadata) {
        writes
            .update_budget(cleared_update(budget_id, request.supplied))
            .await?;
    }
    clean_team_member_fields(updated_kv);
    Ok(())
}
