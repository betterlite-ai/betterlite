use axum::http::StatusCode;

use crate::model_group_data::deployments::{DeploymentSelection, tag_deployments};
use crate::model_group_data::discovery::get_all_access_groups_from_db;
use crate::model_group_data::errors::{GroupDataError, HttpFailure};
use crate::model_group_data::ports::GroupDatabase;

use super::failure::{Operation, WriteFailure, operation_error};
use super::ports::{GroupReload, NameCheck};
use super::selection::{Selection, selection_of};
use super::types::{NewModelGroupRequest, NewModelGroupResponse};
use super::verify::reload_and_verify;

// create_model_group: validation (names before the database check), the exact-name 409, then the tags and the reload verdict.
pub async fn create_model_group<Database, Reload>(
    request: &NewModelGroupRequest,
    database: Option<&Database>,
    names: NameCheck<'_>,
    reload: &Reload,
) -> Result<NewModelGroupResponse, WriteFailure>
where
    Database: GroupDatabase + ?Sized,
    Reload: GroupReload + ?Sized,
{
    tracing::debug!(
        "Creating access group: {} with models: {:?}",
        request.access_group,
        request.model_names
    );
    let selection = validate_request(request, names).await?;
    let Some(database) = database else {
        return Err(WriteFailure::Answer(HttpFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Database not connected. Cannot create access group.".to_owned(),
        }));
    };
    create_inner(request, selection, database, reload)
        .await
        .map_err(|error| operation_error(Operation::Create, &request.access_group, error))
}

// The checks before the missing-database answer: the name first, then the selection, then the names-only read-through.
async fn validate_request(
    request: &NewModelGroupRequest,
    names: NameCheck<'_>,
) -> Result<Selection, WriteFailure> {
    if request.access_group.trim().is_empty() {
        return Err(WriteFailure::Answer(HttpFailure {
            status: StatusCode::BAD_REQUEST,
            message: "access_group is required and cannot be empty".to_owned(),
        }));
    }
    let selection = selection_of(request.model_names.as_deref(), request.model_ids.as_deref())?;
    if matches!(selection, Selection::Ids) {
        return Ok(selection);
    }
    let model_names = request.model_names.as_deref().unwrap_or_default();
    let missing = names
        .missing(model_names)
        .await
        .map_err(WriteFailure::Escaped)?;
    if missing.is_empty() {
        return Ok(selection);
    }
    Err(WriteFailure::Answer(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        message: format!("Model(s) not found: {}", missing.join(", ")),
    }))
}

async fn create_inner<Database, Reload>(
    request: &NewModelGroupRequest,
    selection: Selection,
    database: &Database,
    reload: &Reload,
) -> Result<NewModelGroupResponse, GroupDataError>
where
    Database: GroupDatabase + ?Sized,
    Reload: GroupReload + ?Sized,
{
    let existing = get_all_access_groups_from_db(database).await?;
    if existing.contains_key(&request.access_group) {
        return Err(GroupDataError::Http(HttpFailure {
            status: StatusCode::CONFLICT,
            message: format!(
                "Access group '{}' already exists. Use PUT /access_group/{}/update to modify it.",
                request.access_group, request.access_group
            ),
        }));
    }
    let tagged = match selection {
        Selection::Ids => {
            let ids = request.model_ids.as_deref().unwrap_or_default();
            tag_deployments(
                DeploymentSelection::ByIds(ids),
                &request.access_group,
                database,
            )
            .await?
        }
        Selection::Names => {
            let model_names = request.model_names.as_deref().unwrap_or_default();
            tag_deployments(
                DeploymentSelection::ByNames(model_names),
                &request.access_group,
                database,
            )
            .await?
        }
    };
    let models_updated = tagged.len();
    reload_and_verify(reload, &request.access_group, &tagged).await?;
    tracing::info!(
        "Successfully created access group '{}' with {} models updated",
        request.access_group,
        models_updated
    );
    Ok(NewModelGroupResponse {
        access_group: request.access_group.clone(),
        model_names: request.model_names.clone(),
        model_ids: request.model_ids.clone(),
        models_updated,
    })
}
