use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::model_group_data::budgets::{model_access_group_budget_rows, with_budget};
use crate::model_group_data::discovery::get_all_access_groups_from_db;
use crate::model_group_data::errors::{GroupDataError, HttpFailure};
use crate::model_group_data::ports::GroupDatabase;
use crate::model_group_data::types::AccessGroupInfo;

use super::DATABASE_NOT_CONNECTED;

// ListAccessGroupsResponse: the list body, each group sorted by its access group name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAccessGroupsResponse {
    pub access_groups: Vec<AccessGroupInfo>,
}

// list_access_groups: the group map, then every budget row in one read, joined by group name.
pub async fn list_access_groups<Database>(
    database: Option<&Database>,
) -> Result<ListAccessGroupsResponse, HttpFailure>
where
    Database: GroupDatabase + ?Sized,
{
    let Some(connected) = database else {
        return Err(HttpFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: DATABASE_NOT_CONNECTED.to_owned(),
        });
    };
    match list_access_groups_inner(connected).await {
        Ok(response) => Ok(response),
        // LiteLLM catches every exception here, an HTTPException from an inner read included.
        Err(error) => {
            tracing::error!("Error listing access groups: {error}");
            Err(HttpFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("Failed to list access groups: {error}"),
            })
        }
    }
}

async fn list_access_groups_inner<Database>(
    database: &Database,
) -> Result<ListAccessGroupsResponse, GroupDataError>
where
    Database: GroupDatabase + ?Sized,
{
    let access_groups = get_all_access_groups_from_db(database).await?;
    let budget_rows = model_access_group_budget_rows(database).await?;
    let listed: Vec<AccessGroupInfo> = access_groups
        .values()
        .map(|info| with_budget(info, budget_rows.get(&info.access_group)))
        .collect();
    Ok(ListAccessGroupsResponse {
        access_groups: listed,
    })
}
