use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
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
    if let Some((_, row)) = startup_row(startup, info, group, params) {
        return Some(row.index);
    }
    let indexes = router.indexes_snapshot();
    let requested = text(request, "model")?;
    let model = indexes
        .aliases
        .get(requested)
        .and_then(AliasTarget::resolved)
        .unwrap_or(requested);
    let catalog = router.catalog_snapshot();
    if let Some(priority) = indexes.routing_groups.callable_group(model) {
        let db_model = matches!(info.get("db_model"), Some(Json::Bool(true)));
        let identity = (text(info, "id")?, db_model);
        let selected = Some(row_key(identity, group, params)?);
        let mut candidates = catalog.models.iter().filter(|row| row.model_info == *info);
        let source = candidates.find(|row| {
            let candidate = prioritized(priority, row);
            row_key(identity, &row.model_name, &candidate.litellm_params) == selected
        })?;
        return startup_row(startup, info, group, &source.litellm_params).map(|(_, row)| row.index);
    }
    let inferred = (router.inferred)(model);
    let provider = inferred.as_deref();
    let global = catalog.pattern_router.get_pattern_rows(model, provider);
    let team = text(info, "team_id")
        .and_then(|id| catalog.team_pattern_routers.get(id))
        .and_then(|patterns| patterns.router.get_pattern_rows(model, provider));
    let concrete = text(params, "model")?;
    let mut rows = global.into_iter().chain(team).flatten();
    rows.find_map(|(candidate, spec)| {
        let found = spec.filter(|_| candidate.model == concrete);
        let mut source = found.filter(|row| (&row.model_name, &row.model_info) == (group, info))?;
        let mut original = params.clone();
        *original.get_mut("model")? = source.litellm_params.shift_remove("model")?;
        startup_row(startup, info, group, &original).map(|(_, row)| row.index)
    })
}
