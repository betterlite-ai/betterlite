use axum::http::StatusCode;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_server_base::management_guards::duration::validate_budget_duration;

use crate::model_group_budget::budget::{
    BudgetClock, BudgetPlan, SharedBudgetWrites, plan_budget, reset_at_for,
};
use crate::model_group_budget::errors::{BudgetRouteError, data_failure, guard_failure};
use crate::model_group_budget::request::AccessGroupBudgetRequest;
use crate::model_group_budget::types::DeleteAccessGroupBudgetResponse;
use crate::model_group_data::budgets::{
    budget_response, delete_group_budget_row, evict_group_cache_keys,
};
use crate::model_group_data::discovery::require_group_exists;
use crate::model_group_data::errors::HttpFailure;
use crate::model_group_data::ports::{
    BudgetInclude, GroupBudgetCreate, GroupBudgetUpdate, GroupDatabase, ModelAccessGroupCache,
};
use crate::model_group_data::types::{AccessGroupBudgetResponse, GroupBudgetRow};

pub const BUDGET_FIELDS_REQUIRED: &str =
    "One of max_budget, soft_budget, budget_duration or budget_id is required";

const INCLUDE_BUDGET_TABLE: BudgetInclude = BudgetInclude {
    litellm_budget_table: true,
};

// user_api_key_dict.user_id or litellm_proxy_admin_name
pub struct BudgetActor<'context> {
    pub user_id: Option<&'context str>,
    pub admin_name: &'context str,
}

impl BudgetActor<'_> {
    #[must_use]
    pub fn name(&self) -> &str {
        match self.user_id {
            Some(user_id) => user_id,
            None => self.admin_name,
        }
    }
}

// get_access_group_budget: existence first, then the joined row, with no budget reading as spend 0.0.
pub async fn read_budget<Database>(
    database: &Database,
    access_group: &str,
) -> Result<AccessGroupBudgetResponse, BudgetRouteError>
where
    Database: GroupDatabase + ?Sized,
{
    require_group_exists(access_group, database)
        .await
        .map_err(data_failure)?;
    let row = database
        .budget_find_unique(access_group, INCLUDE_BUDGET_TABLE)
        .await
        .map_err(data_failure)?;
    Ok(budget_response(access_group, row.as_ref()))
}

// set_access_group_budget: the order is presence, duration, existence, existing row, budget write, link, eviction.
pub async fn set_budget<Database, Writes, Cache>(
    database: &Database,
    writes: &Writes,
    cache: &Cache,
    access_group: &str,
    request: &AccessGroupBudgetRequest,
    actor: &BudgetActor<'_>,
    clock: BudgetClock<'_>,
) -> Result<AccessGroupBudgetResponse, BudgetRouteError>
where
    Database: GroupDatabase + ?Sized,
    Writes: SharedBudgetWrites + ?Sized,
    Cache: ModelAccessGroupCache + ?Sized,
{
    if request.is_empty() {
        return Err(fields_required());
    }
    validate_budget_duration(
        request.budget_duration.as_deref(),
        StatusCode::BAD_REQUEST,
        clock.reset,
        ResetClocks {
            reset_now: clock.now,
            calendar_now: clock.now,
            calendar_timezone: None,
        },
        clock.database,
    )
    .map_err(guard_failure)?;
    require_group_exists(access_group, database)
        .await
        .map_err(data_failure)?;
    let existing = database
        .budget_find_unique(access_group, INCLUDE_BUDGET_TABLE)
        .await
        .map_err(data_failure)?;
    let existing_budget_id = existing.as_ref().and_then(|row| row.budget_id.as_deref());
    let plan = plan_budget(request, existing_budget_id)?;
    let actor_name = actor.name();
    let budget_id = apply_plan(writes, plan, actor_name, clock).await?;
    let linked =
        link_row_budget_response(database, access_group, budget_id, actor_name, cache).await?;
    Ok(linked)
}

// the link upsert and the eviction both run after the budget row is committed, in this order
async fn link_row_budget_response<Database, Cache>(
    database: &Database,
    access_group: &str,
    budget_id: Option<String>,
    actor_name: &str,
    cache: &Cache,
) -> Result<AccessGroupBudgetResponse, BudgetRouteError>
where
    Database: GroupDatabase + ?Sized,
    Cache: ModelAccessGroupCache + ?Sized,
{
    let create = GroupBudgetCreate {
        access_group_name: access_group.to_owned(),
        budget_id: budget_id.clone(),
        created_by: actor_name.to_owned(),
        updated_by: actor_name.to_owned(),
    };
    let update = GroupBudgetUpdate {
        budget_id: budget_id.clone(),
        updated_by: actor_name.to_owned(),
    };
    let row: GroupBudgetRow = database
        .budget_upsert(&create, &update, INCLUDE_BUDGET_TABLE)
        .await
        .map_err(data_failure)?;
    evict_group_cache_keys(access_group, cache).await;
    tracing::info!(
        "Set budget {} on access group '{}'",
        budget_id.as_deref().unwrap_or_default(),
        access_group
    );
    Ok(budget_response(access_group, Some(&row)))
}

async fn apply_plan<Writes>(
    writes: &Writes,
    plan: BudgetPlan,
    actor: &str,
    clock: BudgetClock<'_>,
) -> Result<Option<String>, BudgetRouteError>
where
    Writes: SharedBudgetWrites + ?Sized,
{
    match plan {
        BudgetPlan::Link(budget_id) => Ok(budget_id),
        BudgetPlan::Create(fields) => {
            let created = writes.create_budget(&fields, actor).await?;
            Ok(Some(created))
        }
        BudgetPlan::Update { budget_id, fields } => {
            let reset_at = reset_at_for(&fields, clock)?;
            writes
                .update_budget(&budget_id, &fields, reset_at.as_deref(), actor)
                .await?;
            Ok(Some(budget_id))
        }
    }
}

// delete_access_group_budget: the link row goes, the deployments and the shared BudgetTable row stay.
pub async fn clear_budget<Database, Cache>(
    database: &Database,
    cache: &Cache,
    access_group: &str,
) -> Result<DeleteAccessGroupBudgetResponse, BudgetRouteError>
where
    Database: GroupDatabase + ?Sized,
    Cache: ModelAccessGroupCache + ?Sized,
{
    require_group_exists(access_group, database)
        .await
        .map_err(data_failure)?;
    let deleted = delete_group_budget_row(access_group, database, cache)
        .await
        .map_err(data_failure)?;
    let message = if deleted {
        format!("Budget for access group '{access_group}' deleted successfully")
    } else {
        format!("Access group '{access_group}' has no budget to delete")
    };
    Ok(DeleteAccessGroupBudgetResponse {
        access_group: access_group.to_owned(),
        budget_deleted: deleted,
        message,
    })
}

fn fields_required() -> BudgetRouteError {
    BudgetRouteError::Http(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        message: BUDGET_FIELDS_REQUIRED.to_owned(),
    })
}
