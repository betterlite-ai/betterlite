use axum::http::StatusCode;

use crate::model_group_data::budgets::delete_group_budget_row;
use crate::model_group_data::deployments::{GroupChange, update_deployment_group};
use crate::model_group_data::errors::{GroupDataError, HttpFailure};
use crate::model_group_data::ports::{GroupDatabase, ModelAccessGroupCache};

use super::existence::require_existing;
use super::failure::{Operation, WriteFailure, operation_error};
use super::ports::GroupReload;
use super::types::DeleteModelGroupResponse;
use super::verify::reload_and_verify;

// delete_access_group: the exact-name 404, the strips of every DB deployment, the budget link row last, then the reload verdict.
pub async fn delete_access_group<Database, Cache, Reload>(
    access_group: &str,
    database: Option<&Database>,
    cache: &Cache,
    reload: &Reload,
) -> Result<DeleteModelGroupResponse, WriteFailure>
where
    Database: GroupDatabase + ?Sized,
    Cache: ModelAccessGroupCache + ?Sized,
    Reload: GroupReload + ?Sized,
{
    let Some(database) = database else {
        return Err(WriteFailure::Answer(HttpFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Database not connected.".to_owned(),
        }));
    };
    tracing::debug!("Deleting access group: {}", access_group);
    require_existing(access_group, database).await?;
    delete_inner(access_group, database, cache, reload)
        .await
        .map_err(|error| operation_error(Operation::Delete, access_group, error))
}

async fn delete_inner<Database, Cache, Reload>(
    access_group: &str,
    database: &Database,
    cache: &Cache,
    reload: &Reload,
) -> Result<DeleteModelGroupResponse, GroupDataError>
where
    Database: GroupDatabase + ?Sized,
    Cache: ModelAccessGroupCache + ?Sized,
    Reload: GroupReload + ?Sized,
{
    let deployments = database.deployment_find_many(None).await?;
    let mut removed = Vec::new();
    for deployment in &deployments {
        let pair = update_deployment_group(
            &deployment.model_id,
            deployment.model_info.as_ref(),
            access_group,
            GroupChange::Remove,
            database,
        )
        .await?;
        removed.extend(pair);
    }
    let models_updated = removed.len();
    delete_group_budget_row(access_group, database, cache).await?;
    reload_and_verify(reload, access_group, &removed).await?;
    tracing::info!(
        "Successfully deleted access group '{}' from {} deployments",
        access_group,
        models_updated
    );
    Ok(DeleteModelGroupResponse {
        access_group: access_group.to_owned(),
        models_updated,
        message: format!("Access group '{access_group}' deleted successfully"),
    })
}
