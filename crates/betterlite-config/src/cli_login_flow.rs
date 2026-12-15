mod tests;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::sections::settings::SettingsStore;
use crate::types::Config;
use serde::Deserialize;

const COMPLETE_URI: &str = "allow_cli_sso_verification_uri_complete";
const COMPLETE_URI_PATH: &str = "general_settings.allow_cli_sso_verification_uri_complete";
const FORWARDED_FOR: &str = "use_x_forwarded_for";
const FORWARDED_FOR_PATH: &str = "general_settings.use_x_forwarded_for";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}

#[derive(Debug, Default, Deserialize)]
struct General {
    #[serde(rename = "allow_cli_sso_verification_uri_complete")]
    complete_uri: Option<RawFlag>,
    use_x_forwarded_for: Option<RawFlag>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Settings {
    pub complete_uri: bool,
    pub use_x_forwarded_for: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let general = self.general_settings;
        Ok(Settings {
            complete_uri: configured_flag(general.complete_uri, COMPLETE_URI_PATH, lookup)?,
            use_x_forwarded_for: configured_flag(
                general.use_x_forwarded_for,
                FORWARDED_FOR_PATH,
                lookup,
            )?,
        })
    }
}

fn configured_flag<L>(value: Option<RawFlag>, path: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(false),
        Some(RawFlag::Boolean(flag)) => Ok(flag),
        Some(RawFlag::Text(text)) => {
            let name = text.strip_prefix("os.environ/").unwrap_or(path).to_owned();
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(false))
        }
    }
}

impl Settings {
    pub fn load(config: &Config, general: &SettingsStore) -> Result<Self, ConfigError> {
        let mut settings = config.sections.cli_login_flow;
        for (key, flag) in [
            (COMPLETE_URI, &mut settings.complete_uri),
            (FORWARDED_FOR, &mut settings.use_x_forwarded_for),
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
