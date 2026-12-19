use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::JsonData;

use crate::proxy_request_contracts::budget::BudgetNewRequest;

// ast-grep-ignore: no-long-names
use super::create::create_team_member_budget_table;
use super::error::TeamMemberBudgetError;
use super::input::{
    ClearTeamMemberBudget, MemberBudgetLimits, NewTeamMemberBudget, UpsertTeamMemberBudget,
};
use super::metadata::set_metadata_budget_id;
use super::ports::{BudgetIdGenerator, MemberBudgetWrites, TeamBudgetDefaults};
use super::pure::clean_team_member_fields;

// a nonnull value and a field the request carried as null both reach update_budget
fn supplied_update(
    budget_id: String,
    limits: &MemberBudgetLimits,
    supplied: &BTreeSet<String>,
) -> BudgetNewRequest {
    let mut request = BudgetNewRequest {
        budget_id: Some(budget_id),
        max_budget: None,
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        budget_duration: None,
        model_max_budget: None,
        budget_reset_at: None,
        supplied: BTreeSet::new(),
    };
    if limits.team_member_budget.is_some() || supplied.contains("team_member_budget") {
        request.max_budget = limits.team_member_budget;
        request.supplied.insert("max_budget".to_owned());
    }
    if limits.team_member_rpm_limit.is_some() || supplied.contains("team_member_rpm_limit") {
        request.rpm_limit = limits.team_member_rpm_limit;
        request.supplied.insert("rpm_limit".to_owned());
    }
    if limits.team_member_tpm_limit.is_some() || supplied.contains("team_member_tpm_limit") {
        request.tpm_limit = limits.team_member_tpm_limit;
        request.supplied.insert("tpm_limit".to_owned());
    }
    let duration_supplied = supplied.contains("team_member_budget_duration");
    if limits.team_member_budget_duration.is_some() || duration_supplied {
        request
            .budget_duration
            .clone_from(&limits.team_member_budget_duration);
        request.supplied.insert("budget_duration".to_owned());
        if request.budget_duration.is_none() {
            request.supplied.insert("budget_reset_at".to_owned());
        }
    }
    request
}

// clear_team_member_budget_fields: only a named field is nulled, and only a string id is written
fn cleared_update(budget_id: String, supplied: &BTreeSet<String>) -> BudgetNewRequest {
    let mut request = BudgetNewRequest {
        budget_id: Some(budget_id),
        max_budget: None,
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        budget_duration: None,
        model_max_budget: None,
        budget_reset_at: None,
        supplied: BTreeSet::new(),
    };
    for (patch_field, column) in [
        ("team_member_budget", "max_budget"),
        ("team_member_budget_duration", "budget_duration"),
        ("team_member_budget_duration", "budget_reset_at"),
        ("team_member_rpm_limit", "rpm_limit"),
        ("team_member_tpm_limit", "tpm_limit"),
    ] {
        if supplied.contains(patch_field) {
            request.supplied.insert(column.to_owned());
        }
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
    if let Some(budget_id) = defaults.default_budget_id(request.metadata) {
        let update = supplied_update(budget_id, &request.limits, request.supplied);
        let written = writes.update_budget(update).await?;
        tracing::info!(budget_id = %written, "Updated team member budget table");
        set_metadata_budget_id(updated_kv, &written)?;
    } else {
        let create = NewTeamMemberBudget {
            team_alias: request.team_alias,
            team_budget_duration: request.team_budget_duration,
            limits: request.limits,
            supplied: request.supplied,
        };
        // ast-grep-ignore: no-long-names
        create_team_member_budget_table(writes, ids, updated_kv, create).await?;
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
    let update = defaults
        .default_budget_id(request.metadata)
        .map(|budget_id| cleared_update(budget_id, request.supplied));
    apply_update(writes, updated_kv, update).await
}

async fn apply_update(
    writes: &dyn MemberBudgetWrites,
    updated_kv: &mut BTreeMap<String, JsonData>,
    update: Option<BudgetNewRequest>,
) -> Result<(), TeamMemberBudgetError> {
    if let Some(request) = update {
        writes.update_budget(request).await?;
    }
    clean_team_member_fields(updated_kv);
    Ok(())
}
