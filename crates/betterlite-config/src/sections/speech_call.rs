mod tests;

use std::collections::BTreeMap;

use secrecy::SecretString;

use crate::env_integer::timeout::RequestTimeout;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_integer, resolve_number, resolve_secret, resolve_string};
use crate::sections::Section;

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(default)]
    #[serde(rename = "litellm_settings")]
    settings: RawSettings,
}

// every litellm_settings key speech reads as a module global, plus the two numbers it resolves
#[derive(Debug, Default, serde::Deserialize)]
struct RawSettings {
    api_base: Option<String>,
    api_key: Option<SecretString>,
    openai_key: Option<SecretString>,
    organization: Option<String>,
    project: Option<String>,
    azure_key: Option<SecretString>,
    api_version: Option<String>,
    headers: Option<BTreeMap<String, String>>,
    num_retries: Option<RawNumber>,
    request_timeout: Option<RawNumber>,
}

// the litellm globals speech reads; the get_secret names behind them are read per call
#[derive(Debug, Clone)]
pub struct Settings {
    pub request_timeout_seconds: f64,
    pub num_retries: Option<u32>,
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_key: Option<SecretString>,
    pub organization: Option<String>,
    pub project: Option<String>,
    pub azure_key: Option<SecretString>,
    pub api_version: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            request_timeout_seconds: RequestTimeout::DEFAULT_SECONDS,
            num_retries: None,
            api_base: None,
            api_key: None,
            openai_key: None,
            organization: None,
            project: None,
            azure_key: None,
            api_version: None,
            headers: None,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let settings = self.settings;
        Ok(Settings {
            request_timeout_seconds: RequestTimeout::resolve_configured(
                settings.request_timeout,
                lookup,
            )?
            .seconds,
            num_retries: resolve_number(
                settings.num_retries,
                "litellm_settings.num_retries",
                lookup,
                parse_integer,
            )?,
            api_base: resolved_text(settings.api_base, "litellm_settings.api_base", lookup)?,
            api_key: resolve_secret(settings.api_key, "litellm_settings.api_key", lookup)?,
            openai_key: resolve_secret(settings.openai_key, "litellm_settings.openai_key", lookup)?,
            organization: resolved_text(
                settings.organization,
                "litellm_settings.organization",
                lookup,
            )?,
            project: resolved_text(settings.project, "litellm_settings.project", lookup)?,
            azure_key: resolve_secret(settings.azure_key, "litellm_settings.azure_key", lookup)?,
            api_version: resolved_text(
                settings.api_version,
                "litellm_settings.api_version",
                lookup,
            )?,
            headers: settings.headers,
        })
    }
}

fn resolved_text<L>(
    value: Option<String>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    value
        .map(|text| resolve_string(text, path, lookup))
        .transpose()
}
