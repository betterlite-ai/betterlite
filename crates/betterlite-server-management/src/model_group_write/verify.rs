use std::collections::BTreeSet;

use betterlite_models::model_registration::JsonObject;

use crate::model_group_data::errors::GroupDataError;
use crate::model_group_data::reload::raise_if_degraded_serving;

use super::ports::GroupReload;

// The post-write phase: the live snapshot is taken after the database changes, the reload runs even for zero changed rows, and the verdict sees what the reload reported.
pub(crate) async fn reload_and_verify<Reload>(
    reload: &Reload,
    access_group: &str,
    written_models: &[(String, JsonObject)],
) -> Result<(), GroupDataError>
where
    Reload: GroupReload + ?Sized,
{
    let before: BTreeSet<String> = reload.live_model_ids();
    let outcome = reload.clear_cache().await;
    raise_if_degraded_serving(
        &before,
        written_models,
        access_group,
        outcome.still_desired.as_ref(),
        outcome.live_after.as_ref(),
    )
}
