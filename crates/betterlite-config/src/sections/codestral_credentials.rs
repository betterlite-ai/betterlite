use secrecy::SecretString;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::{resolve_secret, resolve_string};
use crate::sections::{Section, resource_sdk_settings};

#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(resource_sdk_settings::Raw);

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub global_base: Option<String>,
    pub api_key: Option<SecretString>,
}

impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let global = self.0.settings;
        Ok(Settings {
            api_key: resolve_secret(global.api_key, "litellm_settings.api_key", lookup)?,
            global_base: global
                .api_base
                .map(|base| resolve_string(base, "litellm_settings.api_base", lookup))
                .transpose()?,
        })
    }
}
