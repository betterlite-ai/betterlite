mod tests;

use crate::loader::ConfigError;
use crate::sections::settings::SettingsStore;
use crate::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;

const COMPLETE_URI: &str = "allow_cli_sso_verification_uri_complete";

#[derive(Clone, Copy, Debug, Default)]
pub struct Settings {
    pub complete_uri: bool,
    pub use_x_forwarded_for: bool,
}

impl Settings {
    pub fn load(config: &Config, general: &SettingsStore) -> Result<Self, ConfigError> {
        let invalid = || ConfigError::InvalidScalar {
            path: format!("general_settings.{COMPLETE_URI}"),
            value: false,
        };
        let complete_uri = match config.document.general_settings.get(COMPLETE_URI) {
            Some(ConfigValue::Bool(flag)) => *flag,
            Some(ConfigValue::Null) => false,
            Some(
                ConfigValue::Text(_)
                | ConfigValue::Number(_)
                | ConfigValue::List(_)
                | ConfigValue::Object(_),
            ) => return Err(invalid()),
            None => general
                .get(COMPLETE_URI)
                .filter(|value| !value.is_null())
                .map(|value| value.as_bool().ok_or_else(invalid))
                .transpose()?
                .unwrap_or_default(),
        };
        Ok(Self {
            complete_uri,
            use_x_forwarded_for: config.sections.trusted_network.use_x_forwarded_for,
        })
    }
}
