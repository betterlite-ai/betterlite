use betterlite_reporting::safe_proxy_config::ConfigValue;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

#[path = "non_llm_config/tests.rs"]
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    agents: Option<ConfigValue>,
    agent_list: Option<ConfigValue>,
    default_vertex_config: Option<ConfigValue>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub agents: Option<ConfigValue>,
    pub agent_list: Option<ConfigValue>,
    pub default_vertex_config: Option<ConfigValue>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            agents: self.agents,
            agent_list: self.agent_list,
            default_vertex_config: self.default_vertex_config,
        })
    }
}
