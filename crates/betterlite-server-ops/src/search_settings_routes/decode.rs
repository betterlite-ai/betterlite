use super::{error::SearchError, record::schema};
use crate::settings_services::schema::resolve_non_null_variant;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::ui_settings_routes::decode::{
    PatchBodyError, decode_ui_settings_patch,
};
use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettings;
use serde::{Deserialize, Serialize};
mod scalar;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum SearchKind {
    Semantic,
    WebSearch,
    ToolSearch,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum SearchSettings {
    Semantic(SemanticSettings),
    WebSearch(WebsearchSettings),
    ToolSearch(MCPToolSearchSettings),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct SemanticSettings {
    pub enabled: bool,
    pub embedding_model: String,
    pub top_k: i64,
    pub similarity_threshold: f64,
}
impl Default for SemanticSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            embedding_model: "text-embedding-3-small".to_owned(),
            top_k: 10,
            similarity_threshold: 0.3,
        }
    }
}
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct WebsearchSettings {
    pub enabled: bool,
    pub enabled_providers: Vec<String>,
    pub search_tool_name: Option<String>,
    pub max_agentic_loops: Option<i64>,
}

pub fn decode_search_settings(
    bytes: &[u8],
    kind: SearchKind,
) -> Result<SearchSettings, SearchError> {
    if bytes.len() > 0x0010_0000 {
        return Err(SearchError::TooLarge);
    }
    if bytes.trim_ascii() == b"null" {
        return Err(SearchError::Body(PatchBodyError::Missing));
    }
    let mut fields = decode_ui_settings_patch(bytes).map_err(SearchError::Body)?;
    let root = schema(kind)?;
    fields.retain(|name, _| root.properties.contains_key(name));
    let mut issues = Vec::new();
    for name in kind.fields() {
        if let (Some(value), Some(node)) = (fields.get_mut(*name), root.properties.get(*name)) {
            if value.is_null() && node.any_of.is_some() {
                continue;
            }
            scalar::normalize(name, value, resolve_non_null_variant(node), &mut issues);
        }
    }
    if !issues.is_empty() {
        return Err(SearchError::Validation(issues));
    }
    let normalized = JsonValue::Object(fields.into_iter().collect());
    Ok(match kind {
        SearchKind::Semantic => SearchSettings::Semantic(serde_json::from_value(normalized)?),
        SearchKind::WebSearch => SearchSettings::WebSearch(serde_json::from_value(normalized)?),
        SearchKind::ToolSearch => SearchSettings::ToolSearch(serde_json::from_value(normalized)?),
    })
}

impl SearchKind {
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
