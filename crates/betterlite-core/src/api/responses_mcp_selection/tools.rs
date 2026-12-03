use std::collections::{BTreeMap, BTreeSet};

use betterlite_mcp::tools::schemas::McpTool;
use betterlite_openai::api::responses_objects::sdk::unions::McpAllowedToolsValue;
use betterlite_prompts::arguments::json::Object;
use serde::{Deserialize, Serialize};

use super::secrets::SecretValue;

pub const LITELLM_PROXY_MCP_SERVER_URL: &str = "litellm_proxy";
pub const LITELLM_PROXY_PREFIX: &str = "litellm_proxy/mcp/";

// the request's tool entry as this slice reads it; keys it doesn't read stay in extra for the request layer
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolConfig {
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<McpAllowedToolsValue>,
    // the mcp tool's credentials, typed here so the flattened extra never carries them as plain strings
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<SecretValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, SecretValue>>,
    #[serde(flatten)]
    pub extra: Object,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SplitMcpTools {
    pub gateway_tools: Vec<McpToolConfig>,
    pub other_tools: Vec<McpToolConfig>,
}

#[must_use]
pub fn mcp_server_url(tool: &McpToolConfig) -> Option<&str> {
    match &tool.kind {
        Some(kind) if kind == "mcp" => tool.server_url.as_deref(),
        Some(_) | None => None,
    }
}

#[must_use]
pub fn names_gateway_explicitly(tool: &McpToolConfig) -> bool {
    match mcp_server_url(tool) {
        Some(url) => url.starts_with(LITELLM_PROXY_MCP_SERVER_URL),
        None => false,
    }
}

#[must_use]
pub fn proxy_path_mcp_name(tool: &McpToolConfig) -> Option<&str> {
    let url = mcp_server_url(tool)?;
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, name) = rest.rsplit_once("/mcp/")?;
    if host.is_empty() || name.is_empty() || name.contains('/') || host.contains('\n') {
        return None;
    }
    Some(name)
}

#[must_use]
pub fn proxy_path_names(tools: &[McpToolConfig]) -> BTreeSet<String> {
    tools
        .iter()
        .filter_map(|tool| proxy_path_mcp_name(tool).map(str::to_owned))
        .collect()
}

#[must_use]
pub fn should_use_mcp_gateway(tools: &[McpToolConfig]) -> bool {
    tools
        .iter()
        .any(|tool| names_gateway_explicitly(tool) || proxy_path_mcp_name(tool).is_some())
}

#[must_use]
pub fn parse_mcp_tools(tools: &[McpToolConfig]) -> SplitMcpTools {
    let (gateway_tools, other_tools): (Vec<McpToolConfig>, Vec<McpToolConfig>) = tools
        .iter()
        .cloned()
        .partition(|tool| names_gateway_explicitly(tool));
    SplitMcpTools {
        gateway_tools,
        other_tools,
    }
}

#[must_use]
pub fn split_mcp_tools(tools: &[McpToolConfig], served: &BTreeSet<String>) -> SplitMcpTools {
    let rewritten: Vec<McpToolConfig> = tools
        .iter()
        .map(|tool| match proxy_path_mcp_name(tool) {
            Some(name) if served.contains(name) => McpToolConfig {
                server_url: Some(format!("{LITELLM_PROXY_PREFIX}{name}")),
                ..tool.clone()
            },
            Some(_) | None => tool.clone(),
        })
        .collect();
    parse_mcp_tools(&rewritten)
}

fn routes_through_gateway_for(tool: &McpToolConfig, served: &BTreeSet<String>) -> bool {
    if names_gateway_explicitly(tool) {
        return true;
    }
    proxy_path_mcp_name(tool).is_some_and(|name| served.contains(name))
}

#[must_use]
pub fn routes_through_gateway(tools: &[McpToolConfig], served: &BTreeSet<String>) -> Vec<bool> {
    tools
        .iter()
        .map(|tool| routes_through_gateway_for(tool, served))
        .collect()
}

#[must_use]
pub fn split_server_prefix_from_name(name: &str, separator: &str) -> (String, String) {
    match name.split_once(separator) {
        Some((prefix, bare_name)) => (bare_name.to_owned(), prefix.to_owned()),
        None => (name.to_owned(), String::new()),
    }
}

#[must_use]
pub fn filter_by_allowed_tools(
    tools: &[McpTool],
    configs: &[McpToolConfig],
    separator: &str,
) -> Vec<McpTool> {
    let mut allowed: BTreeSet<&str> = BTreeSet::new();
    for config in configs {
        if let Some(McpAllowedToolsValue::List(names)) = &config.allowed_tools {
            allowed.extend(names.iter().map(String::as_str));
        }
    }
    if allowed.is_empty() {
        return tools.to_vec();
    }
    tools
        .iter()
        .filter(|tool| allowed_tool_name(&tool.name, &allowed, separator))
        .cloned()
        .collect()
}

fn allowed_tool_name(name: &str, allowed: &BTreeSet<&str>, separator: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let bare_name = split_server_prefix_from_name(name, separator).0;
    allowed.contains(name) || allowed.contains(bare_name.as_str())
}

#[must_use]
pub fn deduplicate_mcp_tools(
    tools: &[McpTool],
    allowed_servers: &[String],
    separator: &str,
) -> (Vec<McpTool>, BTreeMap<String, String>) {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut deduplicated = Vec::new();
    let mut tool_server_map = BTreeMap::new();
    for tool in tools {
        let name = tool.name.as_str();
        if name.is_empty() || !seen.insert(name) {
            continue;
        }
        deduplicated.push(tool.clone());
        let server = match allowed_servers {
            [only] => only.clone(),
            [] | [_, _, ..] => split_server_prefix_from_name(name, separator).1,
        };
        tool_server_map.insert(name.to_owned(), server);
    }
    (deduplicated, tool_server_map)
}
