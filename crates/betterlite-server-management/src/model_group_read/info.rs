use axum::http::StatusCode;

use crate::model_group_data::budgets::with_budget;
use crate::model_group_data::discovery::get_all_access_groups_from_db;
use crate::model_group_data::errors::{GroupDataError, HttpFailure};
use crate::model_group_data::ports::{BudgetInclude, GroupDatabase};
use crate::model_group_data::types::AccessGroupInfo;

use super::DATABASE_NOT_CONNECTED;

// get_access_group_info: the full group map, the exact-name 404, then one joined budget lookup.
pub async fn get_access_group_info<Database>(
    database: Option<&Database>,
    access_group: &str,
) -> Result<AccessGroupInfo, HttpFailure>
where
    Database: GroupDatabase + ?Sized,
{
    let Some(connected) = database else {
        return Err(HttpFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: DATABASE_NOT_CONNECTED.to_owned(),
        });
    };
    match info_inner(connected, access_group).await {
        Ok(info) => Ok(info),
        // Unlike the list handler, this one rethrows an HTTPException unchanged.
        Err(GroupDataError::Http(failure)) => Err(failure),
        Err(error) => {
            tracing::error!("Error getting access group info for '{access_group}': {error}");
            Err(HttpFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("Failed to get access group info: {error}"),
            })
        }
    }
}

async fn info_inner<Database>(
    database: &Database,
    access_group: &str,
) -> Result<AccessGroupInfo, GroupDataError>
where
    Database: GroupDatabase + ?Sized,
{
    let access_groups = get_all_access_groups_from_db(database).await?;
    let Some(info) = access_groups.get(access_group) else {
        return Err(GroupDataError::Http(HttpFailure {
            status: StatusCode::NOT_FOUND,
            message: format!("Access group '{access_group}' not found"),
        }));
    };
    let budget = database
        .budget_find_unique(
            access_group,
            BudgetInclude {
                litellm_budget_table: true,
            },
        )
        .await?;
    Ok(with_budget(info, budget.as_ref()))
}
