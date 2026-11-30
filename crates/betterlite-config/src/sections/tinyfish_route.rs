use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

const ALLOW_AUTHENTICATED_RUNS_VARIABLE: &str = "TINYFISH_ALLOW_AUTHENTICATED_RUNS";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _unused: (),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub allow_authenticated_runs: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // LiteLLM's str_to_bool reads only a literal true, so "1", "yes" and an empty value stay off
        let allow_authenticated_runs = lookup
            .lookup(ALLOW_AUTHENTICATED_RUNS_VARIABLE)
            .is_some_and(|value| value.trim().to_lowercase() == "true");
        Ok(Settings {
            allow_authenticated_runs,
        })
    }
}
