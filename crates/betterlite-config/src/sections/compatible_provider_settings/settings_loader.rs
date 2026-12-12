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
use secrecy::{ExposeSecret as _, SecretString};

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
            Some((model.to_owned(), deployment.litellm_params.call_settings()))
        })
        .collect();
    gdc.deployments = model_list
        .into_iter()
        .map(|deployment| deployment.litellm_params.call_settings())
        .collect();
    gdc.global = gdc_global(raw);
    Ok((gdc, gdc_models))
}

// The global aliases GDC reads from litellm_settings before its own section defaults.
fn gdc_global(raw: &RawSettings) -> gdc_settings::GlobalSettings {
    gdc_settings::GlobalSettings {
        api_base: raw.api_base.clone(),
        gdc_api_base: raw.gdc_api_base.clone(),
        vertex_project: raw.vertex_project.clone(),
        vertex_ai_project: raw.vertex_ai_project.clone(),
        vertex_location: raw.vertex_location.clone(),
        vertex_ai_location: raw.vertex_ai_location.clone(),
    }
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
    let some_text = |value: Option<String>| value.filter(|text| !text.is_empty());
    let some_key =
        |value: Option<SecretString>| value.filter(|key| !key.expose_secret().is_empty());
    agent_hosts.gradient_ai_agent_endpoint = some_text(agent_hosts.gradient_ai_agent_endpoint);
    agent_hosts.heroku_api_base = some_text(agent_hosts.heroku_api_base);
    agent_hosts.hyperbolic_api_base = some_text(agent_hosts.hyperbolic_api_base);
    agent_hosts.lambda_api_base = some_text(agent_hosts.lambda_api_base);
    agent_hosts.inception_api_base = some_text(agent_hosts.inception_api_base);
    agent_hosts.gradient_ai_api_key = some_key(agent_hosts.gradient_ai_api_key);
    agent_hosts.heroku_api_key = some_key(agent_hosts.heroku_api_key);
    agent_hosts.hyperbolic_api_key = some_key(agent_hosts.hyperbolic_api_key);
    agent_hosts.lambda_api_key = some_key(agent_hosts.lambda_api_key);
    agent_hosts.inception_api_key = some_key(agent_hosts.inception_api_key);
    agent_hosts.inception_key = resolve_secret(
        raw.inception_key.clone(),
        "litellm_settings.inception_key",
        lookup,
    )?;
    let mut hosted_chat = hosted_chat_settings::Raw::default().convert(lookup)?;
    hosted_chat.drop_params = raw.drop_params.unwrap_or(hosted_chat.drop_params);
    Ok((agent_hosts, hosted_chat))
}

const PROVIDER_VARIABLES: [&str; 14] = [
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

fn provider_credentials<L>(
    lookup: &L,
) -> (
    BTreeMap<String, SecretString>,
    BTreeMap<ProviderId, JsonProviderCredentials>,
)
where
    L: EnvironmentLookup,
{
    let nonempty = |name: &str| lookup.lookup(name).filter(|value| !value.is_empty());
    let native = PROVIDER_VARIABLES
        .into_iter()
        .filter_map(|name| nonempty(name).map(|value| (name.to_owned(), SecretString::from(value))))
        .collect();
    let mut json = BTreeMap::new();
    for descriptor in JSONProviderRegistry::load().providers.into_values() {
        let api_base = descriptor
            .config
            .api_base_env
            .as_deref()
            .and_then(nonempty)
            .or(Some(descriptor.config.base_url));
        let api_key = nonempty(&descriptor.config.api_key_env).map(SecretString::from);
        json.insert(
            descriptor.provider,
            JsonProviderCredentials { api_base, api_key },
        );
    }
    (native, json)
}

const OPENAI_LIKE_KEY_PATH: &str = "litellm_settings.openai_like_key";

pub(super) fn build_settings<L>(
    raw: RawSettings,
    resource: resource_sdk_settings::Settings,
    lookup: &L,
) -> Result<Settings, ConfigError>
where
    L: EnvironmentLookup,
{
    let (provider_environment, json_provider_credentials) = provider_credentials(lookup);
    let mut host_identity = host_identity_settings::Raw::default().convert(lookup)?;
    host_identity.datarobot_endpoint = host_identity
        .datarobot_endpoint
        .filter(|value| !value.is_empty());
    Ok(Settings {
        api_base: resource.api_base,
        api_key: resource.api_key,
        openai_like_key: resolve_secret(raw.openai_like_key, OPENAI_LIKE_KEY_PATH, lookup)?,
        cometapi_key: resolve_secret(raw.cometapi_key, "litellm_settings.cometapi_key", lookup)?,
        gdc_key: resolve_secret(raw.gdc_key, "litellm_settings.gdc_key", lookup)?,
        gdc_api_base: raw.gdc_api_base,
        bytez_key: resolve_secret(raw.bytez_key, "litellm_settings.bytez_key", lookup)?,
        openai_like: openai_like_settings::Raw::default().convert(lookup)?,
        host_identity,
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
        provider_environment,
        json_provider_credentials,
        agent_hosts: agent_host_settings::Settings::default(),
        hosted_chat: hosted_chat_settings::Settings::default(),
        gdc: gdc_settings::Settings::default(),
        gdc_models: BTreeMap::new(),
    })
}
