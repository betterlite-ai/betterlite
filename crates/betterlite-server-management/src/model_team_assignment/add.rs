use betterlite_db::model_secrets::{ModelSecretsError, prepare_encrypted_model};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use uuid::Uuid;

use super::error::ModelTeamAssignmentError;
use super::json::object_field;
use super::types::{ModelWriter, StoredDeployment, TeamAssignment};
use crate::team_models::request::TeamModelsRequest;
use crate::team_models::service::{append_team_models, team_model_add};
use crate::team_models::store::TeamModelStore;

// _add_model_to_db: every litellm_params string sealed, then the capability slot or the table takes the row.
pub async fn add_model_to_db(
    model: &JsonObject,
    writer: &ModelWriter<'_>,
) -> Result<StoredDeployment, ModelTeamAssignmentError> {
    let prepared =
        prepare_encrypted_model(model, writer.cipher, writer.new_master_key, writer.actor)?;
    let target = writer.slot.unwrap_or(writer.table);
    target.create(&prepared).await
}

// _add_team_model_to_db: a team deployment stores an internal UUID name and registers the public one on the team.
pub async fn add_team_model_to_db<S>(
    deployment: &JsonObject,
    writer: &ModelWriter<'_>,
    teams: &TeamAssignment<'_, S>,
) -> Result<Option<StoredDeployment>, ModelTeamAssignmentError>
where
    S: TeamModelStore + ?Sized,
{
    let info = object_field(deployment, "model_info").ok_or(ModelSecretsError::MissingObject {
        field: "model_info",
    })?;
    let Some(Json::Text(team_id)) = info.get("team_id") else {
        return Ok(None);
    };
    let original = match deployment.get("model_name") {
        Some(Json::Text(name)) => name.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    };
    let mut record = deployment.clone();
    if !original.is_empty()
        && let Some(Json::Object(stored_info)) = record.get_mut("model_info")
    {
        stored_info.insert(
            "team_public_model_name".to_owned(),
            Json::Text(original.clone()),
        );
    }
    let internal = format!("model_name_{team_id}_{}", Uuid::new_v4());
    record.insert("model_name".to_owned(), Json::Text(internal));
    let row = add_model_to_db(&record, writer).await?;
    if !original.is_empty() {
        let store = teams.store.ok_or(ModelTeamAssignmentError::NoDatabase)?;
        append_team_models(store, teams.cache, team_id, &[original], Utc::now()).await?;
    }
    Ok(Some(row))
}

// _setup_new_team_model_assignment: register a newly team-assigned model's public name on the team.
pub async fn setup_team_model_assignment<S>(
    team_id: &str,
    public_model_name: &str,
    teams: &TeamAssignment<'_, S>,
) -> Result<(), ModelTeamAssignmentError>
where
    S: TeamModelStore + ?Sized,
{
    let request = TeamModelsRequest {
        team_id: team_id.to_owned(),
        models: vec![public_model_name.to_owned()],
    };
    team_model_add(
        teams.store,
        teams.access,
        teams.cache,
        teams.caller,
        &request,
    )
    .await?;
    Ok(())
}
