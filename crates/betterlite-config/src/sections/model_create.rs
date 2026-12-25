use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    alerting: Option<Vec<String>>,
}

// add_new_model reads general_settings.get("alerting", []) or [] once the row is saved and alerts only when "slack" is listed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub alerting: Vec<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            alerting: self.general_settings.alerting.unwrap_or_default(),
        })
    }
}

mod tests;
