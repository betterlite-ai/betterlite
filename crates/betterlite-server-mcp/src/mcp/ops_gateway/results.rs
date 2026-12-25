use betterlite_core::api::mcp_client_resources::types::{
    GetPromptResult, Prompt, ReadResourceResult, Resource, ResourceTemplate,
};
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::wire_compat::capabilities::discovery::DiscoverResult;
use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_prompts::arguments::json::Object;
use serde::{Deserialize, Serialize};

// LiteLLM's GatewayResult union: one variant per operation result, each the wire shape the transport converts
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GatewayResult {
    Discover(DiscoverResult),
    ListTools(ListToolsResult),
    ToolCall(ToolCallResult),
    ListPrompts(ListPromptsResult),
    GetPrompt(GetPromptResult),
    ListResources(ListResourcesResult),
    ListResourceTemplates(ListResourceTemplatesResult),
    ReadResource(ReadResourceResult),
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    pub tools: Vec<GatewayTool>,
    pub next_cursor: Option<String>,
    #[serde(rename = "_meta")]
    pub meta: Option<Object>,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPromptsResult {
    pub prompts: Vec<Prompt>,
    pub next_cursor: Option<String>,
    #[serde(rename = "_meta")]
    pub meta: Option<Object>,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourcesResult {
    pub resources: Vec<Resource>,
    pub next_cursor: Option<String>,
    #[serde(rename = "_meta")]
    pub meta: Option<Object>,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourceTemplatesResult {
    pub resource_templates: Vec<ResourceTemplate>,
    pub next_cursor: Option<String>,
    #[serde(rename = "_meta")]
    pub meta: Option<Object>,
}
