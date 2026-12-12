use secrecy::SecretString;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::{Section, mistral_credentials::Globals};

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: Globals,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub chat_base: String,
    pub chat_key: Option<SecretString>,
    pub global_base: Option<String>,
    pub fim_key: Option<SecretString>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            chat_base: "https://codestral.mistral.ai/v1".to_owned(),
            chat_key: None,
            global_base: None,
            fim_key: None,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;
    fn convert<L: EnvironmentLookup>(self, lookup: &L) -> Result<Settings, ConfigError> {
        let (global_base, key) = self.litellm_settings.resolve(lookup)?;
        let read = |name: &str| lookup.lookup(name).filter(|text| !text.is_empty());
        let chat_key = read("CODESTRAL_API_KEY").map(SecretString::from);
        Ok(Settings {
            chat_base: read("CODESTRAL_API_BASE").unwrap_or_else(|| Settings::default().chat_base),
            fim_key: key.or_else(|| chat_key.clone()),
            global_base,
            chat_key,
        })
    }
}
