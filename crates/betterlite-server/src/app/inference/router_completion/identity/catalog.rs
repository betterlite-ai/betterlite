use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;

use super::{StartupRow, startup_row};

// Filtering inactive rows changes catalog positions, but leaves deployment identities intact.
pub(in crate::app::inference::router_completion) fn installed_rows(
    config: &Config,
    catalog: &DeploymentCatalog,
    startup: &BTreeMap<String, StartupRow>,
) -> BTreeMap<String, StartupRow> {
    let mut ids = BTreeMap::new();
    for spec in &catalog.models {
        let Some(Json::Text(model)) = spec.litellm_params.get("model") else {
            continue;
        };
        let Some((id, loaded)) = startup_row(startup, &spec.model_info) else {
            continue;
        };
        let Some(row) = config.model_list.get(loaded.index) else {
            continue;
        };
        if spec.model_name == row.model_name && row.litellm_params.model.as_ref() == Some(model) {
            ids.insert(id.to_owned(), loaded);
        }
    }
    ids
}
