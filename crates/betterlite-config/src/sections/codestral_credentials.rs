use secrecy::SecretString;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::{Section, resource_sdk_settings};

#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Raw(resource_sdk_settings::Raw);

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub chat_base: String,
    pub chat_key: Option<SecretString>,
    pub global_base: Option<String>,
    pub fim_key: Option<SecretString>,
}

impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let global = self.0.convert(lookup)?;
        let read = |name: &str| lookup.lookup(name).filter(|text| !text.is_empty());
        let chat_key = read("CODESTRAL_API_KEY").map(SecretString::from);
        Ok(Settings {
            chat_base: read("CODESTRAL_API_BASE")
                .unwrap_or_else(|| "https://codestral.mistral.ai/v1".to_owned()),
            fim_key: global.api_key.or_else(|| chat_key.clone()),
            global_base: global.api_base,
            chat_key,
        })
    }
}
