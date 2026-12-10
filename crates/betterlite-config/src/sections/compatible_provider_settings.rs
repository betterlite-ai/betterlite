use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::{
    agent_host_settings, cometapi_embedding_credentials, compatible_embedding_settings,
    deepseek_identity, gdc_settings, host_identity_settings, hosted_chat_settings,
    openai_like_settings,
};
use secrecy::SecretString;
use serde::Deserialize;

mod identity;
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
    litellm_params: gdc_settings::CallSettings,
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
    pub host_identity: host_identity_settings::Settings,
    pub hosted_chat: hosted_chat_settings::Settings,
    pub deepseek: deepseek_identity::Settings,
    pub cometapi_credentials: cometapi_embedding_credentials::Settings,
    pub compatible_embedding: compatible_embedding_settings::Settings,
    pub cometapi_api_base: Option<String>,
    pub gdc_api_base_environment: Option<String>,
    pub gdc_api_key_environment: Option<SecretString>,
    pub bytez_api_key_environment: Option<SecretString>,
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
        match identity {
            CompatibleIdentity::Cometapi => identity::resolve_cometapi(self, api_base, api_key),
            CompatibleIdentity::Compactifai => {
                identity::resolve_compactifai(self, api_base, api_key)
            }
            CompatibleIdentity::Gdc => identity::resolve_gdc(self, api_base, api_key),
            CompatibleIdentity::Bytez => identity::resolve_bytez(self, api_key),
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        settings_loader::convert(self, lookup)
    }
}
