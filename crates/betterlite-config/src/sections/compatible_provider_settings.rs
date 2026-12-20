use std::collections::BTreeMap;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::{
    agent_host_settings, cometapi_embedding_credentials, compatible_embedding_settings,
    deepseek_identity, gdc_settings, host_identity_settings, hosted_chat_settings,
    openai_like_settings, resource_sdk_settings,
};
use betterlite_models::identity::provider_id::ProviderId;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

mod settings_loader;

pub const DEFAULT_COMETAPI_API_BASE: &str = "https://api.cometapi.com/v1";
pub const DEFAULT_COMPACTIFAI_API_BASE: &str = "https://api.compactif.ai/v1";

// The litellm module globals the compatible dispatchers read, plus the leaf sections they compose.
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
    #[serde(default)]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: GdcDeployment,
}

#[derive(Debug, Default, Deserialize)]
struct GdcDeployment {
    model: Option<String>,
    vertex_project: Option<String>,
    vertex_ai_project: Option<String>,
    vertex_location: Option<String>,
    vertex_ai_location: Option<String>,
    ssl_verify: Option<gdc_settings::BoolOrString>,
    gdc_token_caching: Option<gdc_settings::BoolOrString>,
}

impl GdcDeployment {
    fn call_settings(&self) -> gdc_settings::CallSettings {
        gdc_settings::CallSettings {
            vertex_project: self.vertex_project.clone(),
            vertex_ai_project: self.vertex_ai_project.clone(),
            vertex_location: self.vertex_location.clone(),
            vertex_ai_location: self.vertex_ai_location.clone(),
            ssl_verify: self.ssl_verify.clone(),
            gdc_token_caching: self.gdc_token_caching.clone(),
        }
    }
}

// One struct reads every litellm_settings key the composed leaves need, because serde hands a map to one struct per call.
#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    openai_like_key: Option<SecretString>,
    cometapi_key: Option<SecretString>,
    gdc_key: Option<SecretString>,
    gdc_api_base: Option<String>,
    bytez_key: Option<SecretString>,
    api_base: Option<String>,
    api_version: Option<String>,
    api_key: Option<SecretString>,
    openai_key: Option<SecretString>,
    azure_key: Option<SecretString>,
    organization: Option<String>,
    vertex_project: Option<String>,
    vertex_location: Option<String>,
    vertex_ai_project: Option<String>,
    vertex_ai_location: Option<String>,
    inception_key: Option<SecretString>,
    drop_params: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    // litellm.api_base and litellm.api_key
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_like_key: Option<SecretString>,
    pub cometapi_key: Option<SecretString>,
    pub gdc_key: Option<SecretString>,
    pub gdc_api_base: Option<String>,
    pub bytez_key: Option<SecretString>,
    pub openai_like: openai_like_settings::Settings,
    pub agent_hosts: agent_host_settings::Settings,
    pub gdc: gdc_settings::Settings,
    pub gdc_models: BTreeMap<String, gdc_settings::CallSettings>,
    pub host_identity: host_identity_settings::Settings,
    pub hosted_chat: hosted_chat_settings::Settings,
    pub deepseek: deepseek_identity::Settings,
    pub cometapi_credentials: cometapi_embedding_credentials::Settings,
    pub compatible_embedding: compatible_embedding_settings::Settings,
    pub cometapi_api_base: Option<String>,
    pub gdc_api_base_environment: Option<String>,
    pub gdc_api_key_environment: Option<SecretString>,
    pub bytez_api_key_environment: Option<SecretString>,
    pub provider_environment: BTreeMap<String, SecretString>,
    pub json_provider_credentials: BTreeMap<ProviderId, JsonProviderCredentials>,
}

#[derive(Debug, Clone, Default)]
pub struct JsonProviderCredentials {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
}

// Which compatible dispatcher resolves its request, and so which litellm globals it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatibleIdentity {
    Cometapi,
    Compactifai,
    Gdc,
    Bytez,
}

impl Settings {
    // LiteLLM's chains fall through empty values: explicit, global or leaf setting, environment alias.
    #[must_use]
    pub fn resolve_identity(
        &self,
        identity: CompatibleIdentity,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, Option<SecretString>) {
        let (base, own, environment) = match identity {
            CompatibleIdentity::Bytez => (
                None,
                self.bytez_key.as_ref(),
                self.bytez_api_key_environment.as_ref(),
            ),
            CompatibleIdentity::Gdc => (
                first_text([
                    api_base,
                    self.gdc_api_base
                        .as_deref()
                        .or(self.gdc.global.gdc_api_base.as_deref()),
                    self.gdc_api_base_environment.as_deref(),
                    self.api_base.as_deref(),
                ]),
                self.gdc_key.as_ref(),
                self.gdc_api_key_environment.as_ref(),
            ),
            CompatibleIdentity::Cometapi => (
                Some(self.cometapi_base(api_base)),
                self.cometapi_key.as_ref(),
                self.cometapi_credentials.api_key.as_ref(),
            ),
            CompatibleIdentity::Compactifai => {
                let (base, host_key) = self.host_identity.resolve_compactifai(api_base, api_key);
                return (
                    Some(base),
                    first_secret([Some(&host_key), self.api_key.as_ref(), None, None]),
                );
            }
        };
        (
            base,
            first_secret([api_key, own, environment, self.api_key.as_ref()]),
        )
    }

    #[must_use]
    pub fn resolve_json_provider(
        &self,
        provider: ProviderId,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> JsonProviderCredentials {
        let configured = self.json_provider_credentials.get(&provider);
        JsonProviderCredentials {
            api_base: first_text([
                api_base,
                configured.and_then(|values| values.api_base.as_deref()),
                None,
                None,
            ]),
            api_key: first_secret([
                api_key,
                configured.and_then(|values| values.api_key.as_ref()),
                None,
                None,
            ]),
        }
    }

    fn cometapi_base(&self, api_base: Option<&str>) -> String {
        first_text([
            api_base,
            self.api_base.as_deref(),
            self.cometapi_api_base.as_deref(),
            None,
        ])
        .unwrap_or_else(|| DEFAULT_COMETAPI_API_BASE.to_owned())
    }
}

fn first_text(values: [Option<&str>; 4]) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn first_secret(values: [Option<&SecretString>; 4]) -> Option<SecretString> {
    values
        .into_iter()
        .flatten()
        .find(|key| !key.expose_secret().is_empty())
        .cloned()
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let raw = self.litellm_settings;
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
        let (agent_hosts, hosted_chat) = settings_loader::host_components(&raw, lookup)?;
        let (gdc, gdc_models) = settings_loader::gdc_components(self.model_list, &raw, lookup)?;
        let mut settings = settings_loader::build_settings(raw, resource, lookup)?;
        settings.agent_hosts = agent_hosts;
        settings.hosted_chat = hosted_chat;
        settings.gdc = gdc;
        settings.gdc_models = gdc_models;
        Ok(settings)
    }
}
