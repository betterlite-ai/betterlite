use std::collections::BTreeMap;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_embedding_dispatch::Settings as EmbeddingSettings;
use betterlite_core::vertex_embedding_dispatch::{Pinned, pin};
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use secrecy::{ExposeSecret as _, SecretString};

use super::VertexEmbeddingSetupError;

pub(super) fn pin_deployment(chat: &mut ChatDeployment, entry: &DeploymentPins) {
    let (project, project_alias, project_secondary) =
        aliased_text(&entry.pins.options, ["vertex_project", "vertex_ai_project"]);
    chat.vertex_project = project;
    chat.vertex_project_alias = project_alias;
    chat.vertex_project_secondary = project_secondary;
    let (location, location_alias, location_secondary) = aliased_text(
        &entry.pins.options,
        ["vertex_location", "vertex_ai_location"],
    );
    chat.vertex_location = location;
    chat.vertex_location_alias = location_alias;
    chat.vertex_location_secondary = location_secondary;
    let (credentials, credentials_alias, credentials_secondary) =
        aliased_credentials(&entry.pins.credentials);
    chat.vertex_credentials = credentials;
    chat.vertex_credentials_alias = credentials_alias;
    chat.vertex_credentials_secondary = credentials_secondary;
    chat.base_model = entry
        .params
        .get("base_model")
        .filter(|value| **value != Json::Null)
        .cloned();
}

// both values of a pinned pair stay reachable: the first is the one the handler reads, the second the pop leaves in the options
#[rustfmt::skip] fn aliased_text(options: &Extra, [primary, secondary]: [&'static str; 2]) -> (Option<String>, Option<&'static str>, Option<(&'static str, String)>) {
    let first = options.get(primary).and_then(option_text);
    let other = options.get(secondary).and_then(option_text);
    match (first, other) {
        (Some(text), rest) => (Some(text), Some(primary), rest.map(|remaining| (secondary, remaining))),
        (None, Some(text)) => (Some(text), Some(secondary), None),
        (None, None) => (None, None, None),
    }
}

// the primary credential is the one the handler reads, and the secondary is the one a truthy primary leaves behind
#[rustfmt::skip] fn aliased_credentials(credentials: &[(&'static str, ConfiguredCredentials)]) -> (Option<SecretString>, Option<&'static str>, Option<(&'static str, SecretString)>) {
    let first = credential_value(credentials, "vertex_credentials");
    let other = credential_value(credentials, "vertex_ai_credentials");
    match (first, other) {
        (Some(value), rest) => (Some(value), Some("vertex_credentials"), rest.map(|remaining| ("vertex_ai_credentials", remaining))),
        (None, Some(value)) => (Some(value), Some("vertex_ai_credentials"), None),
        (None, None) => (None, None, None),
    }
}

fn credential_value(
    credentials: &[(&'static str, ConfiguredCredentials)],
    name: &str,
) -> Option<SecretString> {
    credentials
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, found)| SecretString::from(credential_text(found)))
}

fn option_text(value: &Json) -> Option<String> {
    let Json::Text(text) = value else {
        return None;
    };
    Some(text.clone())
}

fn credential_text(credentials: &ConfiguredCredentials) -> String {
    match credentials {
        ConfiguredCredentials::Text(text) => text.expose_secret().to_owned(),
        ConfiguredCredentials::Source(source) => source.document(),
    }
}

// The core pins plus the raw litellm_params they were read from, for the values the core pin drops.
pub(crate) struct DeploymentPins {
    pub(crate) pins: Pinned,
    pub(crate) params: Extra,
}

pub(crate) fn pinned_deployments(
    deployments: &[ChatDeployment],
    embedding: &EmbeddingSettings,
) -> Result<BTreeMap<String, DeploymentPins>, VertexEmbeddingSetupError> {
    let mut pinned = BTreeMap::new();
    for (deployment, params) in deployments.iter().zip(&embedding.deployments) {
        let DeploymentProvider::Unsupported { model } = &deployment.provider else {
            continue;
        };
        if !(model.starts_with("vertex_ai/") || model.starts_with("vertex_ai_beta/")) {
            continue;
        }
        let pins = pin(&params.0).map_err(|source| VertexEmbeddingSetupError::Pinned {
            model_name: deployment.model_group.clone(),
            source,
        })?;
        pinned.insert(
            deployment.model_id.clone(),
            DeploymentPins {
                pins,
                params: params.0.clone(),
            },
        );
    }
    Ok(pinned)
}
