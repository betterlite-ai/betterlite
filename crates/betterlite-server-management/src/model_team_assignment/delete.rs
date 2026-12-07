use std::collections::BTreeSet;

use super::error::ModelTeamAssignmentError;
use super::types::DeleteEffects;

pub const CONFIG_OBJECT_TYPE: &str = "litellm_proxymodeltable";

// delete_team_models: one transaction deletes the rows, then a publish, then the router eviction under the reconcile lock.
pub async fn delete_team_models(
    team_ids: &[String],
    effects: &mut DeleteEffects<'_>,
) -> Result<Vec<String>, ModelTeamAssignmentError> {
    let deleted = effects.deletion.delete_team_rows(team_ids).await?;
    if !deleted.is_empty() {
        effects.publisher.publish(CONFIG_OBJECT_TYPE).await?;
    }
    let ids: BTreeSet<String> = deleted.iter().cloned().collect();
    let _held = effects.lock.lock().await;
    effects.catalog.remove_auto_router_catalog_entries(&ids);
    if let Some(router) = &mut effects.router {
        for model_id in &deleted {
            router.delete_deployment(model_id);
        }
    }
    Ok(deleted)
}
