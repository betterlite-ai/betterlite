mod tests;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::SettingsStore;
use crate::types::Config;
use serde::Deserialize;

const COMPLETE_URI: &str = "allow_cli_sso_verification_uri_complete";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}

#[derive(Debug, Default, Deserialize)]
struct General {
    #[serde(rename = "allow_cli_sso_verification_uri_complete")]
    complete_uri: Option<bool>,
    use_x_forwarded_for: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Settings {
    pub complete_uri: bool,
    pub use_x_forwarded_for: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let general = self.general_settings;
        Ok(Settings {
            complete_uri: general.complete_uri.unwrap_or_default(),
            use_x_forwarded_for: general.use_x_forwarded_for.unwrap_or_default(),
        })
    }
}

impl Settings {
    pub fn load(config: &Config, general: &SettingsStore) -> Result<Self, ConfigError> {
        let mut settings = config.sections.cli_login_flow;
        for (key, flag) in [
            (COMPLETE_URI, &mut settings.complete_uri),
            ("use_x_forwarded_for", &mut settings.use_x_forwarded_for),
        ] {
            if config.document.general_settings.contains_key(key) {
                continue;
            }
            if let Some(value) = general.get(key).filter(|value| !value.is_null()) {
                *flag = value.as_bool().ok_or_else(|| ConfigError::InvalidScalar {
                    path: format!("general_settings.{key}"),
                    value: false,
                })?;
            }
        }
        Ok(settings)
    }
}
