use betterlite_models::decisions::Json;

use super::add::setup_new_team_model_assignment;
use super::error::ModelTeamAssignmentError;
use super::json::text_field;
use super::types::{StoredDeployment, TeamAssignment};
use crate::model_reload::model_info::model_info_as_mapping;
use crate::team_model_cleanup::deployments::{DeploymentRow, DeploymentRows, team_deployments};
use crate::team_models::request::TeamModelsRequest;
use crate::team_models::service::team_model_delete;
use crate::team_models::store::TeamModelStore;

// _update_existing_team_model_assignment: a rename adds the new public name before it retires the old one.
pub async fn update_existing_team_model_assignment<S>(
    team_id: &str,
    public_model_name: &str,
    db_model: &StoredDeployment,
    teams: &TeamAssignment<'_, S>,
) -> Result<(), ModelTeamAssignmentError>
where
    S: TeamModelStore + ?Sized,
{
    let old_public =
        text_field(&db_model.model_info, "team_public_model_name").filter(|name| !name.is_empty());
    let Some(old_public) = old_public else {
        if !public_model_name.is_empty() {
            setup_new_team_model_assignment(team_id, public_model_name, teams).await?;
        }
        return Ok(());
    };
    if public_model_name == old_public {
        return Ok(());
    }
    let Some(rows) = teams.deployments else {
        tracing::warn!(
            "prisma_client not initialized; skipping public name update entirely to avoid orphaned entries"
        );
        return Ok(());
    };
    let siblings = sibling_rows(rows, team_id, db_model, old_public).await?;
    setup_new_team_model_assignment(team_id, public_model_name, teams).await?;
    if siblings.is_empty() {
        delete_grant(teams, team_id, old_public).await?;
    }
    Ok(())
}

// team_model_delete for the one public name a rename retires, run through the same access check as the register.
async fn delete_grant<S>(
    teams: &TeamAssignment<'_, S>,
    team_id: &str,
    model: &str,
) -> Result<(), ModelTeamAssignmentError>
where
    S: TeamModelStore + ?Sized,
{
    let request = TeamModelsRequest {
        team_id: team_id.to_owned(),
        models: vec![model.to_owned()],
    };
    team_model_delete(
        teams.store,
        teams.access,
        teams.cache,
        teams.caller,
        &request,
    )
    .await?;
    Ok(())
}

async fn sibling_rows(
    rows: &dyn DeploymentRows,
    team_id: &str,
    db_model: &StoredDeployment,
    old_public: &str,
) -> Result<Vec<DeploymentRow>, ModelTeamAssignmentError> {
    Ok(team_deployments(team_id, rows)
        .await?
        .into_iter()
        .filter(|row| row.model_name != db_model.model_name)
        .filter(|row| public_name(row).as_deref() == Some(old_public))
        .collect())
}

// _get_team_public_model_name: only a text model_info value names the deployment's public model.
fn public_name(row: &DeploymentRow) -> Option<String> {
    let mapping = model_info_as_mapping(&row.model_info)?;
    match mapping.get("team_public_model_name") {
        Some(Json::Text(name)) => Some(name.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
