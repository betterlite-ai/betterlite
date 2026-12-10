use std::collections::BTreeMap;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_secret;
use crate::sections::Section as _;
use crate::sections::{
    agent_host_settings, cometapi_embedding_credentials, compatible_embedding_settings,
    deepseek_identity, gdc_settings, host_identity_settings, hosted_chat_settings,
    openai_like_settings, resource_sdk_settings,
};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use secrecy::SecretString;

use super::{JsonProviderCredentials, RawDeployment, RawSettings, Settings};

pub(super) fn gdc_components<L>(
    model_list: Vec<RawDeployment>,
    raw: &RawSettings,
    lookup: &L,
) -> Result<
    (
        gdc_settings::Settings,
        BTreeMap<String, gdc_settings::CallSettings>,
    ),
    ConfigError,
>
where
    L: EnvironmentLookup,
{
    let mut gdc = gdc_settings::Raw::default().convert(lookup)?;
    let gdc_models = model_list
        .iter()
        .filter_map(|deployment| {
            let model = deployment
                .litellm_params
                .model
                .as_deref()?
                .strip_prefix("gdc/")?;
            Some((model.to_owned(), deployment.litellm_params.call.clone()))
        })
        .collect();
    gdc.deployments = model_list
        .into_iter()
        .map(|deployment| deployment.litellm_params.call)
        .collect();
    gdc.global = gdc_settings::GlobalSettings {
        api_base: raw.api_base.clone(),
        gdc_api_base: raw.gdc_api_base.clone(),
        vertex_project: raw.vertex_project.clone(),
        vertex_ai_project: raw.vertex_ai_project.clone(),
        vertex_location: raw.vertex_location.clone(),
        vertex_ai_location: raw.vertex_ai_location.clone(),
    };
    Ok((gdc, gdc_models))
}

pub(super) fn host_components<L>(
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

fn json_provider_credentials<L>(lookup: &L) -> BTreeMap<ProviderId, JsonProviderCredentials>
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
    resource: resource_sdk_settings::Settings,
    lookup: &L,
) -> Result<Settings, ConfigError>
where
    L: EnvironmentLookup,
{
    Ok(Settings {
        api_base: resource.api_base,
        api_key: resource.api_key,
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
        host_identity: host_identity_settings::Raw::default().convert(lookup)?,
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
        provider_environment: provider_environment(lookup),
        json_provider_credentials: json_provider_credentials(lookup),
        agent_hosts: agent_host_settings::Settings::default(),
        hosted_chat: hosted_chat_settings::Settings::default(),
        gdc: gdc_settings::Settings::default(),
        gdc_models: BTreeMap::new(),
    })
}

fn provider_environment<L>(lookup: &L) -> BTreeMap<String, SecretString>
where
    L: EnvironmentLookup,
{
    let names = [
        "BASETEN_API_KEY",
        "CEREBRAS_API_BASE",
        "CEREBRAS_API_KEY",
        "DEEPINFRA_API_BASE",
        "DEEPINFRA_API_KEY",
        "EMPOWER_API_BASE",
        "EMPOWER_API_KEY",
        "FRIENDLI_API_BASE",
        "FRIENDLIAI_API_KEY",
        "FRIENDLI_TOKEN",
        "GALADRIEL_API_BASE",
        "GALADRIEL_API_KEY",
        "GITHUB_API_BASE",
        "GITHUB_API_KEY",
    ];
    names
        .into_iter()
        .filter_map(|name| {
            lookup
                .lookup(name)
                .filter(|value| !value.is_empty())
                .map(|value| (name.to_owned(), SecretString::from(value)))
        })
        .collect()
}
