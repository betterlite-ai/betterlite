use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    router_settings: Router,
}

#[derive(Debug, Default, Deserialize)]
struct Router {
    optional_pre_call_checks: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub enabled: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut enabled = false;
        for check in self
            .router_settings
            .optional_pre_call_checks
            .into_iter()
            .flatten()
        {
            let name = resolve_string(check, "router_settings.optional_pre_call_checks", lookup)?;
            enabled |= name == "router_budget_limiting";
        }
        Ok(Settings { enabled })
    }
}
