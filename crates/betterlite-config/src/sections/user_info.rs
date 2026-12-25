use std::path::PathBuf;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default)]
    disable_master_key_return: Option<LiteralBoolean>,
}

// _process_keys_for_user_info tests the setting with `is True`, so a string "true" and every other value return the key
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LiteralBoolean {
    Boolean(bool),
    Other(IgnoredAny),
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub disable_master_key_return: bool,
    // jiff's own from_env reads TZDIR; the loader resolves it here so no route reads the environment
    pub timezone_directory: Option<PathBuf>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            disable_master_key_return: matches!(
                self.general_settings.disable_master_key_return,
                Some(LiteralBoolean::Boolean(true))
            ),
            timezone_directory: lookup
                .lookup("TZDIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
        })
    }
}
