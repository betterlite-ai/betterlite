use betterlite_config::api::realtime_connect::{
    AZURE_PROTOCOL_VARIABLE, CREDENTIAL_TIMEOUT_VARIABLE, DEFAULT_TIMEOUT_SECONDS,
    RealtimeConnectionSettings,
};
use betterlite_env::{EnvError, number};
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};

use crate::state::ServerState;

pub(super) fn settings(server: &ServerState) -> Result<RealtimeConnectionSettings, EnvError> {
    let nonempty = |value: Option<&str>| value.filter(|text| !text.is_empty()).map(str::to_owned);
    let secret = |value: Option<&SecretString>| {
        value
            .filter(|text| !text.expose_secret().is_empty())
            .cloned()
    };
    let resource = &server.config.sections.resource_sdk_settings;
    let xai = &server.config.sections.xai_identity;
    let environment = &server.shared.environment;
    let timeout = environment
        .get(CREDENTIAL_TIMEOUT_VARIABLE)
        .map_or(Ok(None), |text| number(CREDENTIAL_TIMEOUT_VARIABLE, text))?;
    Ok(RealtimeConnectionSettings {
        api_base: resource.api_base.clone(),
        api_key: resource.api_key.clone(),
        openai_key: resource.openai_key.clone(),
        xai_key: xai.xai_key.clone(),
        vertex_project: resource.vertex_project.clone(),
        vertex_location: resource.vertex_location.clone(),
        azure_api_base: nonempty(resource.azure_api_base.as_deref()),
        azure_api_key: secret(resource.azure_api_key.as_ref()),
        openai_api_key: secret(resource.openai_api_key.as_ref()),
        xai_api_base: xai.api_base.clone(),
        xai_api_key: xai.environment_key.clone(),
        vertexai_credentials: resource
            .vertexai_credentials
            .as_ref()
            .filter(|value| !value.expose_secret().is_empty())
            .map(|value| Json::Text(value.expose_secret().to_owned())),
        vertexai_project: nonempty(resource.vertexai_project.as_deref()),
        vertexai_location: nonempty(resource.vertexai_location.as_deref()),
        azure_realtime_protocol: nonempty(
            environment.get(AZURE_PROTOCOL_VARIABLE).map(String::as_str),
        ),
        credential_timeout_seconds: timeout.unwrap_or(DEFAULT_TIMEOUT_SECONDS),
    })
}
