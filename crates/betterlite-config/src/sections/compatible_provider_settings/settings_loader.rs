use std::collections::BTreeMap;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_secret;
use crate::sections::Section as _;
use crate::sections::{
    agent_host_settings, cometapi_embedding_credentials, compatible_embedding_settings,
    deepseek_identity, gdc_settings, host_identity_settings, hosted_chat_settings,
    openai_like_settings, resource_sdk_settings,
};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use secrecy::SecretString;

use super::{JsonProviderCredentials, RawDeployment, RawSettings, Settings};

pub(super) struct Components {
    resource: resource_sdk_settings::Settings,
    agent_hosts: agent_host_settings::Settings,
    gdc: gdc_settings::Settings,
    hosted_chat: hosted_chat_settings::Settings,
}

pub(super) fn convert_components<L>(
    model_list: Vec<RawDeployment>,
    raw: &RawSettings,
    lookup: &L,
) -> Result<Components, ConfigError>
where
    L: EnvironmentLookup,
{
    let resource = resource_sdk_settings::Raw {
        settings: resource_sdk_settings::RawSettings {
            api_base: raw.api_base.clone(),
            api_version: raw.api_version.clone(),
            api_key: raw.api_key.clone(),
            openai_key: raw.openai_key.clone(),
            azure_key: raw.azure_key.clone(),
            organization: raw.organization.clone(),
            vertex_project: raw.vertex_project.clone(),
            vertex_location: raw.vertex_location.clone(),
        },
    }
    .convert(lookup)?;
    let (agent_hosts, hosted_chat) = host_components(raw, lookup)?;
    let mut gdc = gdc_settings::Raw::default().convert(lookup)?;
    gdc.deployments = model_list
        .into_iter()
        .map(|deployment| deployment.litellm_params)
        .collect();
    gdc.global = gdc_settings::GlobalSettings {
        api_base: raw.api_base.clone(),
        gdc_api_base: raw.gdc_api_base.clone(),
        vertex_project: raw.vertex_project.clone(),
        vertex_ai_project: raw.vertex_ai_project.clone(),
        vertex_location: raw.vertex_location.clone(),
        vertex_ai_location: raw.vertex_ai_location.clone(),
    };
    Ok(Components {
        resource,
        agent_hosts,
        gdc,
        hosted_chat,
    })
}

fn host_components<L>(
    raw: &RawSettings,
    lookup: &L,
) -> Result<
    (
        agent_host_settings::Settings,
        hosted_chat_settings::Settings,
    ),
    ConfigError,
>
where
    L: EnvironmentLookup,
{
    let mut agent_hosts = agent_host_settings::Raw::default().convert(lookup)?;
    agent_hosts.inception_key = resolve_secret(
        raw.inception_key.clone(),
        "litellm_settings.inception_key",
        lookup,
    )?;
    let mut hosted_chat = hosted_chat_settings::Raw::default().convert(lookup)?;
    hosted_chat.drop_params = raw.drop_params.unwrap_or(hosted_chat.drop_params);
    Ok((agent_hosts, hosted_chat))
}

fn json_provider_credentials<L>(
    lookup: &L,
) -> BTreeMap<betterlite_models::identity::provider_id::ProviderId, JsonProviderCredentials>
where
    L: EnvironmentLookup,
{
    JSONProviderRegistry::load()
        .providers
        .into_values()
        .map(|descriptor| {
            let api_base = descriptor
                .config
                .api_base_env
                .as_deref()
                .and_then(|name| lookup.lookup(name))
                .filter(|value| !value.is_empty())
                .or(Some(descriptor.config.base_url));
            let api_key = lookup
                .lookup(&descriptor.config.api_key_env)
                .filter(|value| !value.is_empty())
                .map(SecretString::from);
            (
                descriptor.provider,
                JsonProviderCredentials { api_base, api_key },
            )
        })
        .collect()
}

pub(super) fn build_settings<L>(
    raw: RawSettings,
    components: Components,
    lookup: &L,
) -> Result<Settings, ConfigError>
where
    L: EnvironmentLookup,
{
    Ok(Settings {
        api_base: components.resource.api_base,
        api_key: components.resource.api_key,
        openai_like_key: resolve_secret(
            raw.openai_like_key,
            "litellm_settings.openai_like_key",
            lookup,
        )?,
        cometapi_key: resolve_secret(raw.cometapi_key, "litellm_settings.cometapi_key", lookup)?,
        gdc_key: resolve_secret(raw.gdc_key, "litellm_settings.gdc_key", lookup)?,
        gdc_api_base: raw.gdc_api_base,
        bytez_key: resolve_secret(raw.bytez_key, "litellm_settings.bytez_key", lookup)?,
        openai_like: openai_like_settings::Raw::default().convert(lookup)?,
        agent_hosts: components.agent_hosts,
        gdc: components.gdc,
        host_identity: host_identity_settings::Raw::default().convert(lookup)?,
        hosted_chat: components.hosted_chat,
        deepseek: deepseek_identity::Raw::default().convert(lookup)?,
        cometapi_credentials: cometapi_embedding_credentials::Raw::default().convert(lookup)?,
        compatible_embedding: compatible_embedding_settings::Raw::default().convert(lookup)?,
        cometapi_api_base: lookup
            .lookup("COMETAPI_API_BASE")
            .filter(|value| !value.is_empty()),
        gdc_api_base_environment: lookup
            .lookup("GDC_API_BASE")
            .filter(|value| !value.is_empty()),
        gdc_api_key_environment: lookup
            .lookup("GDC_API_KEY")
            .filter(|value| !value.is_empty())
            .map(SecretString::from),
        bytez_api_key_environment: lookup
            .lookup("BYTEZ_API_KEY")
            .filter(|value| !value.is_empty())
            .map(SecretString::from),
        json_provider_credentials: json_provider_credentials(lookup),
    })
}
