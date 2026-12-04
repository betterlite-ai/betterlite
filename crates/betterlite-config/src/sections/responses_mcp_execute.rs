use betterlite_env::number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _no_yaml_keys: (),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub traceback_lines: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            traceback_lines: 100,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let Some(raw) = lookup.lookup("MAXIMUM_TRACEBACK_LINES_TO_LOG") else {
            return Ok(Settings::default());
        };
        match number::<i64>("MAXIMUM_TRACEBACK_LINES_TO_LOG", &raw) {
            Ok(Some(traceback_lines)) => Ok(Settings { traceback_lines }),
            Ok(None) => Ok(Settings::default()),
            Err(_source) => {
                tracing::warn!("MAXIMUM_TRACEBACK_LINES_TO_LOG is invalid; using 100");
                Ok(Settings::default())
            }
        }
    }
}
