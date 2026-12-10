use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_secret;
use crate::sections::Section;
use crate::sections::{
    agent_host_settings, cometapi_embedding_credentials, compatible_embedding_settings,
    deepseek_identity, gdc_settings, host_identity_settings, hosted_chat_settings,
    openai_like_settings, resource_sdk_settings,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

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
    // LiteLLM's dispatcher chains, each value falling through when empty or absent:
    // explicit, litellm global or the leaf's own section, environment alias, litellm.api_key.
    #[must_use]
    pub fn resolve_identity(
        &self,
        identity: CompatibleIdentity,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, Option<SecretString>) {
        match identity {
            CompatibleIdentity::Cometapi => {
                let base = first_text([
                    api_base,
                    self.api_base.as_deref(),
                    self.cometapi_api_base.as_deref(),
                    None,
                ])
                .unwrap_or_else(|| DEFAULT_COMETAPI_API_BASE.to_owned());
                let key = first_secret([
                    api_key,
                    self.cometapi_key.as_ref(),
                    self.cometapi_credentials.api_key.as_ref(),
                    self.api_key.as_ref(),
                ]);
                (Some(base), key)
            }
            CompatibleIdentity::Compactifai => {
                let (base, host_key) = self.host_identity.resolve_compactifai(api_base, api_key);
                let key = first_secret([Some(&host_key), self.api_key.as_ref(), None, None]);
                (Some(base), key)
            }
            CompatibleIdentity::Gdc => {
                let configured_base =
                    self.gdc_api_base
                        .as_deref()
                        .or(self.gdc.global.gdc_api_base.as_deref());
                let base = first_text([
                    api_base,
                    configured_base,
                    self.gdc_api_base_environment.as_deref(),
                    self.api_base.as_deref(),
                ]);
                let key = first_secret([
                    api_key,
                    self.gdc_key.as_ref(),
                    self.gdc_api_key_environment.as_ref(),
                    self.api_key.as_ref(),
                ]);
                (base, key)
            }
            CompatibleIdentity::Bytez => {
                let key = first_secret([
                    api_key,
                    self.bytez_key.as_ref(),
                    self.bytez_api_key_environment.as_ref(),
                    self.api_key.as_ref(),
                ]);
                (None, key)
            }
        }
    }
}

fn first_text<'text>(values: [Option<&'text str>; 4]) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn first_secret<'secret>(values: [Option<&'secret SecretString>; 4]) -> Option<SecretString> {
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
        let resource = resource_sdk_settings::Raw {
            settings: resource_sdk_settings::RawSettings {
                api_base: self.litellm_settings.api_base.clone(),
                api_version: self.litellm_settings.api_version.clone(),
                api_key: self.litellm_settings.api_key.clone(),
                openai_key: self.litellm_settings.openai_key.clone(),
                azure_key: self.litellm_settings.azure_key.clone(),
                organization: self.litellm_settings.organization.clone(),
                vertex_project: self.litellm_settings.vertex_project.clone(),
                vertex_location: self.litellm_settings.vertex_location.clone(),
            },
        }
        .convert(lookup)?;
        let mut agent_hosts = agent_host_settings::Raw::default().convert(lookup)?;
        agent_hosts.inception_key = resolve_secret(
            self.litellm_settings.inception_key,
            "litellm_settings.inception_key",
            lookup,
        )?;
        let mut hosted_chat = hosted_chat_settings::Raw::default().convert(lookup)?;
        hosted_chat.drop_params = self
            .litellm_settings
            .drop_params
            .unwrap_or(hosted_chat.drop_params);
        let mut gdc = gdc_settings::Raw::default().convert(lookup)?;
        gdc.deployments = self
            .model_list
            .into_iter()
            .map(|deployment| deployment.litellm_params)
            .collect();
        gdc.global = gdc_settings::GlobalSettings {
            api_base: self.litellm_settings.api_base,
            gdc_api_base: self.litellm_settings.gdc_api_base.clone(),
            vertex_project: self.litellm_settings.vertex_project,
            vertex_ai_project: self.litellm_settings.vertex_ai_project,
            vertex_location: self.litellm_settings.vertex_location,
            vertex_ai_location: self.litellm_settings.vertex_ai_location,
        };
        Ok(Settings {
            api_base: resource.api_base,
            api_key: resource.api_key,
            openai_like_key: resolve_secret(
                self.litellm_settings.openai_like_key,
                "litellm_settings.openai_like_key",
                lookup,
            )?,
            cometapi_key: resolve_secret(
                self.litellm_settings.cometapi_key,
                "litellm_settings.cometapi_key",
                lookup,
            )?,
            gdc_key: resolve_secret(
                self.litellm_settings.gdc_key,
                "litellm_settings.gdc_key",
                lookup,
            )?,
            gdc_api_base: self.litellm_settings.gdc_api_base,
            bytez_key: resolve_secret(
                self.litellm_settings.bytez_key,
                "litellm_settings.bytez_key",
                lookup,
            )?,
            openai_like: openai_like_settings::Raw::default().convert(lookup)?,
            agent_hosts,
            gdc,
            host_identity: host_identity_settings::Raw::default().convert(lookup)?,
            hosted_chat,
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
        })
    }
}
