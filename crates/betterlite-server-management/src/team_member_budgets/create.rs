use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

use super::error::TeamMemberBudgetError;
use super::input::{NewBudgetRequest, NewTeamMemberBudget};
use super::metadata::set_metadata_budget_id;
use super::ports::{BudgetIdGenerator, MemberBudgetWrites};
use super::pure::{clean_team_member_fields, create_duration, generated_budget_id};

// ast-grep-ignore: no-long-names
pub async fn create_team_member_budget_table(
    writes: &dyn MemberBudgetWrites,
    ids: &dyn BudgetIdGenerator,
    data: &mut BTreeMap<String, JsonData>,
    request: NewTeamMemberBudget<'_>,
) -> Result<(), TeamMemberBudgetError> {
    let supplied = request.supplied.contains("team_member_budget_duration");
    let duration = create_duration(
        request.team_budget_duration,
        request.limits.team_member_budget_duration.as_deref(),
        supplied,
    );
    let budget_request = NewBudgetRequest {
        budget_id: generated_budget_id(request.team_alias, &ids.hex()),
        max_budget: request.limits.team_member_budget,
        rpm_limit: request.limits.team_member_rpm_limit,
        tpm_limit: request.limits.team_member_tpm_limit,
        budget_duration: duration,
    };
    let budget_id = writes.new_budget(budget_request).await?;
    set_metadata_budget_id(data, &budget_id)?;
    clean_team_member_fields(data);
    Ok(())
}
