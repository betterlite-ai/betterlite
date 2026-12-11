use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::{Section, settings::JsonValue};
use serde::Deserialize;
use std::collections::BTreeMap;
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: Settings,
}

// Keep stored blocks intact until the owning route resolves its model and defaults.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Settings {
    pub mcp_semantic_tool_filter: Option<BTreeMap<String, JsonValue>>,
    pub websearch_interception_params: Option<BTreeMap<String, JsonValue>>,
    pub mcp_tool_search: Option<BTreeMap<String, JsonValue>>,
}

impl Section for Raw {
    type Settings = Settings;
    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(self.litellm_settings)
    }
}
