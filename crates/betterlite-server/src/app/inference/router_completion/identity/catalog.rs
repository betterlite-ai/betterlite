use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;

// Filtering inactive rows changes catalog positions, but leaves deployment identities intact.
pub(in crate::app::inference::router_completion) fn installed_rows(
    config: &Config,
    catalog: &DeploymentCatalog,
    aliases: &BTreeMap<String, usize>,
) -> BTreeMap<String, usize> {
    let mut ids = BTreeMap::new();
    for spec in &catalog.models {
        if matches!(spec.model_info.get("db_model"), Some(Json::Bool(true))) {
            continue;
        }
        let Some(Json::Text(model)) = spec.litellm_params.get("model") else {
            continue;
        };
        let Some(id) = spec.id() else { continue };
        let Some(index) = aliases.get(id).copied() else {
            continue;
        };
        let Some(row) = config.model_list.get(index) else {
            continue;
        };
        if spec.model_name == row.model_name && row.litellm_params.model.as_ref() == Some(model) {
            ids.insert(id.to_owned(), index);
        }
    }
    ids
}
