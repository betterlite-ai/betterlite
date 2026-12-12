use secrecy::SecretString;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::providers::mistral::resources;
use crate::resolve::{resolve_secret, resolve_string};
use crate::sections::Section;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    pub(super) litellm_settings: Globals,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Globals {
    api_base: Option<String>,
    api_key: Option<SecretString>,
}

impl Globals {
    pub(super) fn resolve(
        self,
        lookup: &dyn EnvironmentLookup,
    ) -> Result<(Option<String>, Option<SecretString>), ConfigError> {
        let base = self
            .api_base
            .map(|value| resolve_string(value, "litellm_settings.api_base", lookup))
            .transpose()?;
        Ok((
            base,
            resolve_secret(self.api_key, "litellm_settings.api_key", lookup)?,
        ))
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub api_base: String,
    pub api_key: Option<SecretString>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            api_base: "https://api.mistral.ai/v1".to_owned(),
            api_key: None,
        }
    }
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
    fn convert<L: EnvironmentLookup>(self, lookup: &L) -> Result<Settings, ConfigError> {
        let (base, key) = self.litellm_settings.resolve(lookup)?;
        let env = resources::resolve(lookup)?;
        Ok(Settings {
            api_base: base
                .or(env.api_base)
                .unwrap_or_else(|| Settings::default().api_base),
            api_key: key.or(env.api_key),
        })
    }
}
