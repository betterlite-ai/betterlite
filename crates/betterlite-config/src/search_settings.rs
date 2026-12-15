use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::{Section, settings::JsonValue};
use serde::Deserialize;
use std::collections::BTreeMap;
mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    search_tools: Option<JsonValue>,
    #[serde(default)]
    general_settings: RawGeneral,
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawGeneral {
    search_tools: Option<JsonValue>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    mcp_semantic_tool_filter: Option<BTreeMap<String, JsonValue>>,
    websearch_interception_params: Option<BTreeMap<String, JsonValue>>,
    mcp_tool_search: Option<BTreeMap<String, JsonValue>>,
}

// Keep stored blocks intact until the owning route resolves its model and defaults.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub search_tools: Option<JsonValue>,
    pub general_search_tools: Option<JsonValue>,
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
        Ok(Settings {
            search_tools: self.search_tools,
            general_search_tools: self.general_settings.search_tools,
            mcp_semantic_tool_filter: self.litellm_settings.mcp_semantic_tool_filter,
            websearch_interception_params: self.litellm_settings.websearch_interception_params,
            mcp_tool_search: self.litellm_settings.mcp_tool_search,
        })
    }
}
