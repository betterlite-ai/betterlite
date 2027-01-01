use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}

#[derive(Debug, Default, Deserialize)]
struct General {
    #[serde(default)]
    passthrough_managed_object_ids: Flag,
}

// A typed YAML bool also accepts quoted text, but only a boolean or null is valid here.
#[derive(Debug, Default, Deserialize)]
#[serde(
    untagged,
    expecting = "a boolean at general_settings.passthrough_managed_object_ids"
)]
enum Flag {
    Boolean(bool),
    #[default]
    Unset,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub managed_object_ids: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            managed_object_ids: matches!(
                self.general_settings.passthrough_managed_object_ids,
                Flag::Boolean(true)
            ),
        })
    }
}
