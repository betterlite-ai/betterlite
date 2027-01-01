use std::collections::BTreeMap;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::{
    agent_host_settings, gdc_settings, hosted_chat_settings, resource_sdk_settings,
};
use secrecy::SecretString;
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
    pub agent_hosts: agent_host_settings::Settings,
    pub gdc: gdc_settings::Settings,
    pub gdc_models: BTreeMap<String, gdc_settings::CallSettings>,
    pub hosted_chat: hosted_chat_settings::Settings,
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
        settings_loader::build_settings(raw, self.model_list, resource, lookup)
    }
}
