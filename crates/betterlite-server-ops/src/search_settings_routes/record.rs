use super::{
    decode::{SearchKind, SearchSettings},
    error::SearchError,
};
use crate::settings_services::{
    keys::SettingKey,
    records::SettingsRecord,
    schema::{RootSchema, root_schema},
};
use betterlite_config::sections::settings::JsonValue;
use std::collections::BTreeMap;

pub struct Record {
    pub schema: RootSchema,
    pub values: BTreeMap<String, JsonValue>,
}
impl SettingsRecord for Record {
    fn schema(&self) -> &RootSchema {
        &self.schema
    }
    fn values(&self) -> BTreeMap<String, JsonValue> {
        self.values.clone()
    }
    fn field_default(&self, field_name: &str) -> Option<JsonValue> {
        self.schema
            .properties
            .get(field_name)
            .and_then(|field| field.passthrough.get("default"))
            .cloned()
    }
}

pub fn schema(kind: SearchKind) -> Result<RootSchema, SearchError> {
    let source = match kind {
        SearchKind::Semantic => include_str!("fixtures/semantic.json"),
        SearchKind::WebSearch => include_str!("fixtures/web.json"),
        SearchKind::ToolSearch => include_str!("fixtures/tool.json"),
    };
    Ok(root_schema(&serde_json::from_str(source)?)?)
}
impl SearchSettings {
    pub fn record(&self, kind: SearchKind) -> Result<Record, SearchError> {
        let values = serde_json::from_slice(&serde_json::to_vec(self)?)?;
        Ok(Record {
            schema: schema(kind)?,
            values,
        })
    }
}
impl SearchKind {
    #[must_use]
    pub const fn setting(self) -> SettingKey {
        match self {
            Self::Semantic => SettingKey::McpSemanticToolFilter,
            Self::WebSearch => SettingKey::WebsearchInterceptionParams,
            Self::ToolSearch => SettingKey::McpToolSearch,
        }
    }
    #[must_use]
    pub const fn endpoint(self) -> &'static str {
        match self {
            Self::Semantic => "mcp_semantic_filter_settings",
            Self::WebSearch => "websearch_interception_settings",
            Self::ToolSearch => "mcp_tool_search_settings",
        }
    }
    #[must_use]
    pub const fn forbidden(self) -> &'static str {
        match self {
            Self::Semantic => "Only proxy admins can update MCP semantic filter settings.",
            Self::WebSearch => "Only proxy admins can update web search interception settings.",
            Self::ToolSearch => "Only proxy admins can update MCP tool search settings.",
        }
    }
    #[must_use]
    pub fn message(self) -> String {
        let title = match self {
            Self::Semantic => "MCP Semantic Filter",
            Self::WebSearch => "Web search interception",
            Self::ToolSearch => "MCP tool search",
        };
        format!(
            "{title} settings updated successfully. Changes will be applied across all pods within 10 seconds."
        )
    }

    #[must_use]
    pub const fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Semantic => &[
                "enabled",
                "embedding_model",
                "top_k",
                "similarity_threshold",
            ],
            Self::WebSearch => &[
                "enabled",
                "enabled_providers",
                "search_tool_name",
                "max_agentic_loops",
            ],
            Self::ToolSearch => &[
                "embedding_model",
                "top_k",
                "similarity_threshold",
                "core_tools",
            ],
        }
    }
}
