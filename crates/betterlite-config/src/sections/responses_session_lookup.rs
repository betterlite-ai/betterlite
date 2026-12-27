mod tests;

use crate::api::responses_session_history::{SessionLookupSettings, loads_session_lookup_settings};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _unused: (),
}

pub type Settings = SessionLookupSettings;

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(loads_session_lookup_settings(lookup)?)
    }
}
