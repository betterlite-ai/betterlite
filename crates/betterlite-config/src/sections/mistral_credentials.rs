use secrecy::SecretString;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::providers::mistral::resources;
use crate::sections::{Section, resource_sdk_settings};

#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(resource_sdk_settings::Raw);

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub api_base: String,
    pub api_key: Option<SecretString>,
}

impl Settings {
    #[must_use]
    pub fn resolve<'call>(
        &'call self,
        base: Option<&'call str>,
        key: Option<&'call SecretString>,
    ) -> (&'call str, Option<&'call SecretString>) {
        (
            base.unwrap_or(&self.api_base),
            key.or(self.api_key.as_ref()),
        )
    }
}

impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let global = self.0.convert(lookup)?;
        let env = resources::resolve(lookup)?;
        Ok(Settings {
            api_base: global
                .api_base
                .or(env.api_base)
                .unwrap_or_else(|| "https://api.mistral.ai/v1".to_owned()),
            api_key: global.api_key.or(env.api_key),
        })
    }
}
