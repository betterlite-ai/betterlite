mod tests;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;

#[must_use]
pub fn internal_to_public(
    deployments: &[DeploymentSpec],
    enabled: bool,
) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    if !enabled {
        return names;
    }
    for deployment in deployments {
        let Some(Json::Text(team_id)) = deployment.model_info.get("team_id") else {
            continue;
        };
        let Some(Json::Text(public_name)) = deployment.model_info.get("team_public_model_name")
        else {
            continue;
        };
        if team_id.is_empty() || public_name.is_empty() {
            continue;
        }
        let prefix = format!("model_name_{team_id}_");
        if !deployment.model_name.starts_with(&prefix) {
            continue;
        }
        // LiteLLM builds the map with dict(), so a later deployment of the same key wins.
        names.insert(deployment.model_name.clone(), public_name.clone());
    }
    names
}

fn response_lookup_map(
    model_names: &[String],
    internal_map: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for name in model_names {
        let response = internal_map.get(name).unwrap_or(name);
        if seen.insert(response.clone()) {
            entries.push((response.clone(), name.clone()));
        }
    }
    entries
}

#[must_use]
pub fn listing_entries(
    model_names: &[String],
    deployments: &[DeploymentSpec],
    enabled: bool,
) -> Vec<(String, String)> {
    let internal_map = internal_to_public(deployments, enabled);
    if internal_map.is_empty() {
        return model_names
            .iter()
            .map(|name| (name.clone(), name.clone()))
            .collect();
    }
    response_lookup_map(model_names, &internal_map)
}

#[must_use]
pub fn resolve_public_name(
    model_id: &str,
    available_models: &[String],
    deployments: &[DeploymentSpec],
    enabled: bool,
) -> String {
    let internal_map = internal_to_public(deployments, enabled);
    if internal_map.is_empty() {
        return model_id.to_owned();
    }
    response_lookup_map(available_models, &internal_map)
        .into_iter()
        .find_map(|(response, lookup)| (response.as_str() == model_id).then_some(lookup))
        .unwrap_or_else(|| model_id.to_owned())
}
