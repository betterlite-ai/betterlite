use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::routing_timeouts::seconds::Seconds;

use super::{declared_params, file_params};
use crate::app::inference::router_completion::deadlines::seconds;

// Filtering inactive rows changes catalog positions, but leaves deployment identities intact.
pub(in crate::app::inference::router_completion) fn installed_rows(
    config: &Config,
    catalog: &DeploymentCatalog,
    aliases: &BTreeMap<String, usize>,
    env: &BTreeMap<String, String>,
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
        let Some(index) = aliases
            .get(id)
            .copied()
            .or_else(|| referenced_row(config, spec, env))
        else {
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

// The catalog retains the original request_timeout text even when the loader's numeric conversion lost trailing zeros.
fn referenced_row(
    config: &Config,
    spec: &DeploymentSpec,
    env: &BTreeMap<String, String>,
) -> Option<usize> {
    let id = spec.id()?;
    let key = "request_timeout";
    let Json::Text(text) = spec.litellm_params.get(key)? else {
        return None;
    };
    let duration = seconds(&spec.litellm_params, key).ok()?;
    let timeouts = &config.sections.routing_timeouts.deployments;
    for (index, row) in config.model_list.iter().enumerate() {
        if row.model_info.id.is_some() || row.model_name != spec.model_name {
            continue;
        }
        let fields = declared_params(config, index)?;
        if !matches!(fields.get(key), Some(ConfigValue::Text(reference)) if reference.starts_with("os.environ/"))
            || timeouts.get(index)?.request_timeout.map(Seconds) != duration
        {
            continue;
        }
        let mut params = file_params(config, index, env, fields);
        params.insert(key.to_owned(), Json::Text(text.clone()));
        if generate_model_id(&row.model_name, &params) == id {
            return Some(index);
        }
    }
    None
}
