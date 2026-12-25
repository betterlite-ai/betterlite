use secrecy::SecretString;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::{Section, resource_sdk_settings};

#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(resource_sdk_settings::Raw);

// only litellm's module settings; the Codestral variables are read when a call runs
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
        let global = self.0.convert(lookup)?;
        Ok(Settings {
            global_base: global.api_base,
            api_key: global.api_key,
        })
    }
}
