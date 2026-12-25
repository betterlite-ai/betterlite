use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_management::model_info_v1::error::ModelInfoError;
use betterlite_server_management::model_info_v2::error::ModelInfoV2Error;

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

pub(crate) mod tests;
