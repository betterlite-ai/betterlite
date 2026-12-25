mod tests;

use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use crate::env_integer::timeout::{RequestTimeout, TimeoutError};
use crate::loader::{ConfigError, ConfigLoader, EnvironmentLookup};
use crate::types::Config;

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error(transparent)]
    Timeout(#[from] TimeoutError),
    #[error(transparent)]
    Config(#[from] ConfigError),
}

// The litellm globals the realtime HTTP configs read, with the SDK's REQUEST_TIMEOUT; the environment names are read per call.
#[derive(Debug, Clone)]
pub struct RealtimeHttpCallSettings {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_key: Option<SecretString>,
    pub request_timeout_seconds: f64,
}

impl RealtimeHttpCallSettings {
    // The globals a loaded config already holds, with the SDK's resolved timeout.
    #[must_use]
    pub fn from_config(config: &Config, request_timeout_seconds: f64) -> Self {
        let resource = &config.sections.resource_sdk_settings;
        Self {
            api_base: resource.api_base.clone().filter(|text| !text.is_empty()),
            api_key: non_empty_secret(resource.api_key.as_ref()),
            openai_key: non_empty_secret(resource.openai_key.as_ref()),
            request_timeout_seconds,
        }
    }
}

// Loads the whole config, so an unsupported key fails here exactly as it does for every other section.
pub fn load_settings<L>(source: &str, lookup: L) -> Result<RealtimeHttpCallSettings, SettingsError>
where
    L: EnvironmentLookup,
{
    let timeout = RequestTimeout::resolve(&lookup)?;
    let config = ConfigLoader { lookup }.load(source)?;
    Ok(RealtimeHttpCallSettings::from_config(
        &config,
        timeout.seconds,
    ))
}

fn non_empty_secret(value: Option<&SecretString>) -> Option<SecretString> {
    value
        .filter(|secret| !secret.expose_secret().is_empty())
        .cloned()
}
