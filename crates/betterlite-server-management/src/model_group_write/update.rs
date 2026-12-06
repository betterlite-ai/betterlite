use axum::http::StatusCode;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;

use crate::model_group_data::deployments::{
    DeploymentSelection, GroupChange, tag_deployments, update_deployment_group,
};
use crate::model_group_data::errors::{GroupDataError, HttpFailure};
use crate::model_group_data::ports::GroupDatabase;

use super::existence::require_existing;
use super::failure::{Operation, WriteFailure, operation_error};
use super::ports::{GroupReload, NameCheck};
use super::selection::{Selection, selection_of};
use super::types::{NewModelGroupResponse, UpdateModelGroupRequest};
use super::verify::reload_and_verify;

// update_access_group: the database check first, then the selection, the existence 404, the names check, and the strip-then-tag phase.
pub async fn update_access_group<Database, Reload>(
    access_group: &str,
    request: &UpdateModelGroupRequest,
    database: Option<&Database>,
    names: NameCheck<'_>,
    reload: &Reload,
) -> Result<NewModelGroupResponse, WriteFailure>
where
    Database: GroupDatabase + ?Sized,
    Reload: GroupReload + ?Sized,
{
    let Some(database) = database else {
        return Err(WriteFailure::Answer(HttpFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Database not connected.".to_owned(),
        }));
    };
    tracing::debug!(
        "Updating access group: {} with models: {:?}",
        access_group,
        request.model_names
    );
    let selection = selection_of(request.model_names.as_deref(), request.model_ids.as_deref())?;
    require_existing(access_group, database).await?;
    if matches!(selection, Selection::Names) {
        let model_names = request.model_names.as_deref().unwrap_or_default();
        let missing = names
            .missing(model_names)
            .await
            .map_err(WriteFailure::Escaped)?;
        if !missing.is_empty() {
            return Err(WriteFailure::Answer(HttpFailure {
                status: StatusCode::BAD_REQUEST,
                message: format!("Model(s) not found: {}", missing.join(", ")),
            }));
        }
    }
    update_inner(access_group, request, selection, database, reload)
        .await
        .map_err(|error| operation_error(Operation::Update, access_group, error))
}

async fn update_inner<Database, Reload>(
    access_group: &str,
    request: &UpdateModelGroupRequest,
    selection: Selection,
    database: &Database,
    reload: &Reload,
) -> Result<NewModelGroupResponse, GroupDataError>
where
    Database: GroupDatabase + ?Sized,
    Reload: GroupReload + ?Sized,
{
    let deployments = database.deployment_find_many(None).await?;
    let mut stripped = Vec::new();
    for deployment in &deployments {
        let pair = update_deployment_group(
            &deployment.model_id,
            deployment.model_info.as_ref(),
            access_group,
            GroupChange::Remove,
            database,
        )
        .await?;
        stripped.extend(pair);
    }
    let updated = match selection {
        Selection::Ids => {
            let ids = request.model_ids.as_deref().unwrap_or_default();
            tag_deployments(DeploymentSelection::ByIds(ids), access_group, database).await?
        }
        Selection::Names => {
            let model_names = request.model_names.as_deref().unwrap_or_default();
            tag_deployments(
                DeploymentSelection::ByNames(model_names),
                access_group,
                database,
            )
            .await?
        }
    };
    let models_updated = updated.len();
    let merged = merge_pairs(&stripped, &updated);
    reload_and_verify(reload, access_group, &merged).await?;
    tracing::info!(
        "Successfully updated access group '{}' with {} models updated",
        access_group,
        models_updated
    );
    Ok(NewModelGroupResponse {
        access_group: access_group.to_owned(),
        model_names: request.model_names.clone(),
        model_ids: request.model_ids.clone(),
        models_updated,
    })
}

// The verdict's input set: the stripped pairs first, each updated pair replacing its id in place or appending a new one, as dict(stripped) | dict(updated) does.
pub(crate) fn merge_pairs(
    stripped: &[(String, JsonObject)],
    updated: &[(String, JsonObject)],
) -> Vec<(String, JsonObject)> {
    let mut merged: IndexMap<String, JsonObject> = IndexMap::new();
    for (model_id, model_info) in stripped.iter().chain(updated) {
        merged.insert(model_id.clone(), model_info.clone());
    }
    merged.into_iter().collect()
}
