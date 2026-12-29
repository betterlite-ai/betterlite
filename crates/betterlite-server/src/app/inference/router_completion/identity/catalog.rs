use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::router_completion::types::Deployment;
use sha2::{Digest as _, Sha256};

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
        let Some((id, loaded)) = startup_row(
            startup,
            &spec.model_info,
            &spec.model_name,
            &spec.litellm_params,
        ) else {
            continue;
        };
        let Some(row) = config.model_list.get(loaded.index) else {
            continue;
        };
        if spec.model_name == row.model_name && row.litellm_params.model.as_ref() == Some(model) {
            ids.insert(id, loaded);
        }
    }
    ids
}

// The public ID concatenates names and values. JSON preserves their types and boundaries.
pub(super) fn row_key(id: (&str, bool), group: &str, params: &JsonObject) -> Option<String> {
    let fields = params.iter().collect::<BTreeMap<_, _>>();
    let bytes = serde_json::to_vec(&(id, group, fields)).ok()?;
    Some(hex::encode(Sha256::digest(bytes)))
}

pub(in crate::app::inference::router_completion) fn selection(
    startup: &BTreeMap<String, StartupRow>,
    router: &ProxyRouter,
    deployment: &Deployment,
    request: &JsonObject,
) -> Option<usize> {
    let info = &deployment.model_info;
    let group = &deployment.model_name;
    let params = &deployment.litellm_params;
    let model = text(request, "model");
    if !group.contains('*') {
        if let Some((_, row)) = startup_row(startup, info, group, params) {
            return Some(row.index);
        }
        let indexes = router.indexes_snapshot();
        let priority = indexes.routing_groups.callable_group(model?)?;
        let catalog = router.catalog_snapshot();
        let source = catalog.models.iter().find(|row| {
            row.model_name == *group
                && row.model_info == *info
                && prioritized(priority, row).litellm_params == *params
        })?;
        return startup_row(startup, info, group, &source.litellm_params).map(|(_, row)| row.index);
    }
    let supplied = text(request, "custom_llm_provider");
    let provider = (router.inferred)(model?);
    let patterns = &router.catalog_snapshot().pattern_router;
    let rows = patterns.get_pattern_rows(model?, supplied.or(provider.as_deref()))?;
    rows.into_iter().find_map(|(candidate, spec)| {
        if candidate.model != text(params, "model")? {
            return None;
        }
        let wildcard = spec?.litellm_params.shift_remove("model")?;
        let mut original = params.clone();
        original.insert("model".to_owned(), wildcard);
        startup_row(startup, info, group, &original).map(|(_, row)| row.index)
    })
}
