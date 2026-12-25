mod tests;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::{resolve_secret, resolve_string};
use crate::sections::Section;
use secrecy::SecretString;

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(default)]
    #[serde(rename = "litellm_settings")]
    pub settings: RawSettings,
}

// transcription's provider branches read the litellm module globals, never a model deployment
#[derive(Debug, Default, serde::Deserialize)]
pub struct RawSettings {
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_key: Option<SecretString>,
    pub azure_key: Option<SecretString>,
    pub organization: Option<String>,
    pub drop_params: Option<bool>,
}

// the globals the base, key, token and organization chains read before their get_secret names, which are read per call
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_key: Option<SecretString>,
    pub azure_key: Option<SecretString>,
    pub organization: Option<String>,
    pub drop_params: Option<bool>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            api_base: optional_string(self.settings.api_base, "litellm_settings.api_base", lookup)?,
            api_version: optional_string(
                self.settings.api_version,
                "litellm_settings.api_version",
                lookup,
            )?,
            api_key: resolve_secret(self.settings.api_key, "litellm_settings.api_key", lookup)?,
            openai_key: resolve_secret(
                self.settings.openai_key,
                "litellm_settings.openai_key",
                lookup,
            )?,
            azure_key: resolve_secret(
                self.settings.azure_key,
                "litellm_settings.azure_key",
                lookup,
            )?,
            organization: optional_string(
                self.settings.organization,
                "litellm_settings.organization",
                lookup,
            )?,
            drop_params: self.settings.drop_params,
        })
    }
}

fn optional_string<L>(
    value: Option<String>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        Some(text) => Ok(Some(resolve_string(text, path, lookup)?)),
        None => Ok(None),
    }
}
