use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::{Section, settings::JsonValue};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
mod tests;

#[derive(Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    search_tools: Option<JsonValue>,
    #[serde(default)]
    general_settings: RawGeneral,
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

impl fmt::Debug for Raw {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Raw").finish_non_exhaustive()
    }
}

#[derive(Default, Deserialize)]
struct RawGeneral {
    search_tools: Option<JsonValue>,
}

impl fmt::Debug for RawGeneral {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawGeneral").finish_non_exhaustive()
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    mcp_semantic_tool_filter: Option<BTreeMap<String, JsonValue>>,
    websearch_interception_params: Option<BTreeMap<String, JsonValue>>,
    mcp_tool_search: Option<BTreeMap<String, JsonValue>>,
}

// Keep stored blocks intact until the owning route resolves its model and defaults.
#[derive(Clone, Default)]
pub struct Settings {
    pub search_tools: Option<JsonValue>,
    pub general_search_tools: Option<JsonValue>,
    pub mcp_semantic_tool_filter: Option<BTreeMap<String, JsonValue>>,
    pub websearch_interception_params: Option<BTreeMap<String, JsonValue>>,
    pub mcp_tool_search: Option<BTreeMap<String, JsonValue>>,
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings").finish_non_exhaustive()
    }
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
