use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::model_info_v1::Deployment as ModelInfoDeployment;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_info_v1::error::ModelInfoError;
use betterlite_server_management::model_info_v2::error::ModelInfoV2Error;

use crate::state::shared::Shared;

// Why a listed row cannot become the DeploymentSpec the scope annotation reads; the v1 and v2 errors convert from it.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct SpecOfRowError(String);

impl From<SpecOfRowError> for ModelInfoError {
    fn from(error: SpecOfRowError) -> Self {
        Self::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    }
}

impl From<SpecOfRowError> for ModelInfoV2Error {
    fn from(error: SpecOfRowError) -> Self {
        Self::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    }
}

// load_config's Router over the same config, built once when the routes mount.
pub(crate) fn build_router(
    config: &Config,
    prepare: fn(&Config, &mut [ModelEntry]),
    shared: &Shared,
) -> Option<Arc<ProxyRouter>> {
    let mut parts = RouterParts::from_shared(config, false, &shared.secrets, &shared.environment)
        .inspect_err(|error| tracing::error!(%error, "could not resolve model_info"))
        .ok()?;
    prepare(config, &mut parts.entries);
    parts.drop_generated_ptu_ids(config);
    match ProxyRouter::build(parts) {
        Ok(router) => Some(Arc::new(router)),
        Err(error) => {
            tracing::error!(%error, "the model routes could not build the router");
            None
        }
    }
}

// The keys RouterParts leaves out that the model info routes' rows carry, by model_list position.
pub(crate) fn lay_over(config: &Config, entries: &mut [ModelEntry]) {
    let settings = &config.sections.model_info_v1;
    let limits = &config.sections.auth_limit_inputs.deployments;
    for (index, entry) in entries.iter_mut().enumerate() {
        if let Some(deployment) = settings.deployments.get(index) {
            lay_info(&mut entry.model_info, deployment);
            if let Some(name) = &deployment.litellm_credential_name {
                entry.litellm_params.insert(
                    "litellm_credential_name".to_owned(),
                    Json::Text(name.clone()),
                );
            }
        }
        let Some(declared) = limits.get(index) else {
            continue;
        };
        for (key, limit) in [
            (
                "default_api_key_tpm_limit",
                &declared.default_api_key_tpm_limit,
            ),
            (
                "default_api_key_rpm_limit",
                &declared.default_api_key_rpm_limit,
            ),
        ] {
            if let Some(value) = limit {
                entry.litellm_params.insert(key.to_owned(), value.clone());
            }
        }
    }
}

fn lay_info(info: &mut JsonObject, deployment: &ModelInfoDeployment) {
    for (key, value) in [
        ("team_id", &deployment.team_id),
        ("team_public_model_name", &deployment.team_public_model_name),
        ("base_model", &deployment.base_model),
    ] {
        if let Some(text) = value {
            // The manager's answer, including a missing value, takes precedence over the earlier process lookup.
            info.entry(key.to_owned())
                .or_insert_with(|| Json::Text(text.clone()));
        }
    }
    if let Some(discoverable) = deployment.discoverable {
        info.insert("discoverable".to_owned(), Json::Bool(discoverable));
    }
}

// One listed row as the deployment spec the scope annotation reads; a wildcard row keeps its deployment's id.
pub(crate) fn spec_of_row(row: &JsonObject) -> Result<DeploymentSpec, SpecOfRowError> {
    let name = match row.get("model_name") {
        Some(Json::Text(name)) => name.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            String::new()
        }
    };
    let params = match row.get("litellm_params") {
        Some(Json::Object(params)) => params.clone(),
        None | Some(Json::Null) => JsonObject::new(),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(SpecOfRowError("litellm_params is not an object".to_owned()));
        }
    };
    let info = match row.get("model_info") {
        Some(Json::Object(info)) => info.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            JsonObject::new()
        }
    };
    let mut extra = JsonObject::new();
    for (key, value) in row {
        if !matches!(key.as_str(), "model_name" | "litellm_params" | "model_info") {
            extra.insert(key.clone(), value.clone());
        }
    }
    let mut spec = DeploymentSpec::new(name, params, info.clone(), extra, String::new)
        .map_err(|error| SpecOfRowError(error.to_string()))?;
    // DeploymentSpec::new leaves nulls out of its dump, and an enriched model_info keeps them in the answer.
    for (key, _) in info.iter().filter(|(_, value)| matches!(value, Json::Null)) {
        spec.model_info.entry(key.clone()).or_insert(Json::Null);
    }
    Ok(spec)
}

// load_config's Router.set_model_list: each management deployment as a row, with an id and without its api key.
pub(crate) fn prepare_management(_config: &Config, entries: &mut [ModelEntry]) {
    for entry in entries {
        if !entry.model_info.contains_key("id") {
            let id = generate_model_id(&entry.model_name, &entry.litellm_params);
            entry.model_info.insert("id".to_owned(), Json::Text(id));
        }
        entry.litellm_params.shift_remove("api_key");
    }
}

mod tests;
