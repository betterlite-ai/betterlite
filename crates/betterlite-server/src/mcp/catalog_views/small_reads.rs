use betterlite_mcp::tools::schemas::McpTool;
use serde::{Deserialize, Serialize};

mod group_listing;
mod peer_address;
mod tests;
mod tool_listing;

pub(crate) use group_listing::access_groups;
pub(crate) use peer_address::client_ip;
pub(crate) use tool_listing::tools;

#[derive(Serialize, Deserialize)]
pub(crate) struct ToolsResponse {
    pub(crate) tools: Vec<McpTool>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct AccessGroupsResponse {
    pub(crate) access_groups: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ClientIpResponse {
    pub(crate) ip: Option<String>,
}
