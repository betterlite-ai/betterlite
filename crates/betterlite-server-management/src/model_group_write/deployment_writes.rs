use super::selection::Selection;
use crate::model_group_data::deployments::{
    DeploymentSelection, GroupChange, tag_deployments, update_deployment_group,
};
use crate::model_group_data::errors::GroupDataError;
use crate::model_group_data::ports::GroupDatabase;
use crate::model_group_data::types::DeploymentRow;
use betterlite_models::model_registration::JsonObject;
// B823's _update_deployments_with_access_group step create and update share: ids win when both lists are nonempty.
pub(crate) async fn tag_selection<Database>(
    selection: Selection,
    model_names: Option<&[String]>,
    model_ids: Option<&[String]>,
    access_group: &str,
    database: &Database,
) -> Result<Vec<(String, JsonObject)>, GroupDataError>
where
    Database: GroupDatabase + ?Sized,
{
    let deployments = match selection {
        Selection::Ids => DeploymentSelection::ByIds(model_ids.unwrap_or_default()),
        Selection::Names => DeploymentSelection::ByNames(model_names.unwrap_or_default()),
    };
    tag_deployments(deployments, access_group, database).await
}
// The strip step update and delete run over every database deployment before their own writes.
pub(crate) async fn strip_group<Database>(
    deployments: &[DeploymentRow],
    access_group: &str,
    database: &Database,
) -> Result<Vec<(String, JsonObject)>, GroupDataError>
where
    Database: GroupDatabase + ?Sized,
{
    let mut stripped = Vec::new();
    for deployment in deployments {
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
    Ok(stripped)
}
