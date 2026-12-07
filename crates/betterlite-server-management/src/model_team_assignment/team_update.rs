use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use uuid::Uuid;

use super::add::setup_new_team_model_assignment;
use super::error::ModelTeamAssignmentError;
use super::existing::update_existing_team_model_assignment;
use super::json::{text_field, without_nulls};
use super::patch::update_db_model;
use super::ptu::{
    check_ptu_fields_allowed, check_ptu_model_info, check_ptu_unpriced, merged_ptu_model_info,
};
use super::types::{
    PatchSources, StoredDeployment, TeamAssignment, TeamUpdateContext, UpdateDeployment,
};
use crate::jobs::ptu::attribution::PtuAttribution;
use crate::model_write_fields::access::ModelCall;
use crate::team_models::store::TeamModelStore;

// _update_team_model_in_db: authorizes the team in the patch, validates PTU, writes the row, then moves the team grant.
pub async fn update_team_model_in_db<S>(
    db_model: &StoredDeployment,
    patch: &UpdateDeployment,
    sources: &PatchSources<'_>,
    teams: &TeamAssignment<'_, S>,
    context: &TeamUpdateContext<'_, '_>,
) -> Result<StoredDeployment, ModelTeamAssignmentError>
where
    S: TeamModelStore + ?Sized,
{
    let patch_team_id = patch
        .model_info
        .as_ref()
        .and_then(|info| text_field(info, "team_id"));
    context
        .model_write
        .can_make_model_call(teams.caller, patch_team_id, ModelCall::TeamAction)
        .await?;
    check_team_ptu(db_model, patch, sources.attribution).await?;
    let Some(patch_team_id) = patch_team_id else {
        let update = update_db_model(db_model, patch, sources).await?;
        return Ok(context.writer.update(&db_model.model_id, &update).await?);
    };
    let public = get_public_model_name(patch, db_model);
    let mut effective = patch.clone();
    let mut info = effective.model_info.take().unwrap_or_default();
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text(public.clone()),
    );
    effective.model_info = Some(info);
    let db_team_id = text_field(&db_model.model_info, "team_id");
    let is_new = db_team_id != Some(patch_team_id);
    effective.model_name = if is_new {
        Some(format!("model_name_{patch_team_id}_{}", Uuid::new_v4()))
    } else {
        None
    };
    let update = update_db_model(db_model, &effective, sources).await?;
    let row = context.writer.update(&db_model.model_id, &update).await?;
    if is_new {
        setup_new_team_model_assignment(patch_team_id, &public, teams).await?;
    } else {
        update_existing_team_model_assignment(patch_team_id, &public, db_model, teams).await?;
    }
    Ok(row)
}

// The PTU checks run before the row write, and the merged model_info is what has to satisfy the invariant.
async fn check_team_ptu(
    db_model: &StoredDeployment,
    patch: &UpdateDeployment,
    attribution: &dyn PtuAttribution,
) -> Result<(), ModelTeamAssignmentError> {
    if let Some(info) = &patch.model_info {
        check_ptu_fields_allowed(info, attribution).await?;
        let merged = merged_ptu_model_info(&db_model.model_info, Some(info), attribution).await;
        check_ptu_model_info(&merged)?;
    }
    let merged =
        merged_ptu_model_info(&db_model.model_info, patch.model_info.as_ref(), attribution).await;
    let supplied = patch
        .litellm_params
        .as_ref()
        .map_or_else(JsonObject::new, without_nulls);
    check_ptu_unpriced(&merged, &supplied, attribution).await?;
    Ok(())
}

// _get_public_model_name: a genuine rename wins, then the stored public name, then the legacy row name.
#[must_use]
pub fn get_public_model_name(patch: &UpdateDeployment, db_model: &StoredDeployment) -> String {
    let patch_team = patch
        .model_info
        .as_ref()
        .and_then(|info| text_field(info, "team_id"));
    let team_id = patch_team
        .filter(|team_id| !team_id.is_empty())
        .or_else(|| text_field(&db_model.model_info, "team_id"));
    let incoming = patch.model_name.as_deref().filter(|name| !name.is_empty());
    if let Some(incoming) = incoming
        && !is_internal_shape(team_id, incoming)
        && incoming != db_model.model_name
    {
        return incoming.to_owned();
    }
    if let Some(public) =
        text_field(&db_model.model_info, "team_public_model_name").filter(|name| !name.is_empty())
    {
        return public.to_owned();
    }
    db_model.model_name.clone()
}

fn is_internal_shape(team_id: Option<&str>, name: &str) -> bool {
    let Some(team_id) = team_id else {
        return false;
    };
    !name.is_empty() && name.starts_with(&format!("model_name_{team_id}_"))
}
