use std::collections::BTreeMap;

use betterlite_db::mcp_stored_contracts::JsonValue;
use indexmap::IndexMap;
use serde::Serialize;

use crate::mcp::catalog_guard::types::MCPTool;

use super::ports::OutcomeWire;

// ListMCPToolsRestAPIResponseObject: the tool fields keep defaults except name, description and inputSchema
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolResponseObject {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub input_schema: BTreeMap<String, JsonValue>,
    pub execution: Option<BTreeMap<String, JsonValue>>,
    #[serde(rename = "outputSchema")]
    pub output_schema: Option<BTreeMap<String, JsonValue>>,
    pub icons: Option<Vec<JsonValue>>,
    pub annotations: Option<BTreeMap<String, JsonValue>>,
    #[serde(rename = "_meta")]
    pub meta: Option<BTreeMap<String, JsonValue>>,
    pub mcp_info: BTreeMap<String, JsonValue>,
}

impl ToolResponseObject {
    #[must_use]
    pub fn from_tool(tool: &MCPTool, mcp_info: BTreeMap<String, JsonValue>) -> Self {
        Self {
            name: tool.name.clone(),
            title: None,
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            execution: None,
            output_schema: None,
            icons: None,
            annotations: None,
            meta: None,
            mcp_info,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VirtualToolDefinition {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: BTreeMap<String, JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolsBody<T> {
    pub tools: Vec<T>,
    pub error: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AggregateBody {
    pub tools: Vec<ToolResponseObject>,
    pub error: Option<String>,
    pub message: String,
    pub server_outcomes: IndexMap<String, OutcomeWire>,
}
