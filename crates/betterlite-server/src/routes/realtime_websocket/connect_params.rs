use betterlite_core::api::realtime_connect::RealtimeConnectParams;
use betterlite_core::api::realtime_connect::declared::{DeclaredError, declared, declared_params};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

mod tests;

#[derive(Debug, Error)]
pub(super) enum ParamsError {
    #[error("the realtime call data is not JSON: {0}")]
    Json(#[source] serde_json::Error),
    #[error(transparent)]
    Declared(DeclaredError),
}

// response_kwargs = {**litellm_params, **kwargs}: the pre-call data's keys win, and the picked deployment fills what they leave out
pub(super) fn connect_params(
    data: &JsonMap,
    deployment: &ChatDeployment,
) -> Result<RealtimeConnectParams, ParamsError> {
    let document = serde_json::to_value(data).map_err(ParamsError::Json)?;
    let mut kwargs =
        serde_json::from_value::<IndexMap<String, Json>>(document).map_err(ParamsError::Json)?;
    for (name, text) in pinned_vertex(deployment) {
        kwargs.entry(name.to_owned()).or_insert(Json::Text(text));
    }
    let api_base = declared::<String>(&mut kwargs, "api_base").map_err(ParamsError::Declared)?;
    let api_key =
        declared::<SecretString>(&mut kwargs, "api_key").map_err(ParamsError::Declared)?;
    let api_version = declared(&mut kwargs, "api_version").map_err(ParamsError::Declared)?;
    let timeout = declared::<f64>(&mut kwargs, "timeout").map_err(ParamsError::Declared)?;
    let mut params = declared_params(&mut kwargs, RealtimeConnectParams::default())
        .map_err(ParamsError::Declared)?;
    let configured_base = (!deployment.api_base.is_empty()).then(|| deployment.api_base.clone());
    params.api_base = api_base.or(configured_base);
    params.api_key = api_key.or_else(|| deployment.api_key.clone());
    params.api_version = api_version;
    params.timeout = Some(timeout.unwrap_or(deployment.timeout_seconds));
    Ok(params)
}

// the deployment's Vertex project, location and credentials under the names its litellm_params gave them, both names when it set both
fn pinned_vertex(deployment: &ChatDeployment) -> Vec<(&'static str, String)> {
    let credentials = deployment
        .vertex_credentials
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned());
    let mut pinned = Vec::new();
    for (alias, value) in [
        (
            deployment.vertex_project_alias,
            deployment.vertex_project.clone(),
        ),
        (
            deployment.vertex_location_alias,
            deployment.vertex_location.clone(),
        ),
        (deployment.vertex_credentials_alias, credentials),
    ] {
        if let (Some(name), Some(text)) = (alias, value) {
            pinned.push((name, text));
        }
    }
    pinned.extend(deployment.vertex_project_secondary.clone());
    pinned.extend(deployment.vertex_location_secondary.clone());
    let secondary_credentials = deployment.vertex_credentials_secondary.as_ref();
    pinned.extend(
        secondary_credentials.map(|(name, secret)| (*name, secret.expose_secret().to_owned())),
    );
    pinned
}
