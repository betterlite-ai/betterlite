use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const ALERTING_PATH: &str = "general_settings.alerting";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: RawGeneral,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    #[serde(default)]
    alerting: Option<Vec<String>>,
}

// general_settings.alerting, the list the user invitation email fallback checks for "email"
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub alerting: Vec<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let Some(destinations) = self.general_settings.alerting else {
            return Ok(Settings::default());
        };
        let mut alerting = Vec::with_capacity(destinations.len());
        for (index, destination) in destinations.into_iter().enumerate() {
            alerting.push(resolve_string(
                destination,
                &format!("{ALERTING_PATH}.{index}"),
                lookup,
            )?);
        }
        Ok(Settings { alerting })
    }
}
