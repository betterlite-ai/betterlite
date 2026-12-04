use std::error::Error as StdError;

use betterlite_mcp::tools::schemas::{McpTool, mcp_tool_to_anthropic};
use betterlite_models::decisions::Json;
use serde::Serialize;

use crate::api::responses_mcp_selection::tools::McpToolConfig;
use crate::api::responses_mcp_tool_selection::should_auto_execute_tools;

use super::error::MessagesMcpError;

// every request tool as the selector reads it; the JSON round trip keeps nested shapes and types
pub(super) fn parse_tools<Failure>(
    tools: Option<&[Json]>,
) -> Result<Vec<McpToolConfig>, MessagesMcpError<Failure>>
where
    Failure: StdError + Send + Sync + 'static,
{
    let Some(tools) = tools else {
        return Ok(Vec::new());
    };
    let mut configs = Vec::with_capacity(tools.len());
    for tool in tools {
        let config: McpToolConfig = serde_json::from_value(serde_json::to_value(tool)?)?;
        configs.push(config);
    }
    Ok(configs)
}

// _should_auto_execute_tools reads only require_approval; a gateway tool's authorization and headers never leave SecretValue
pub(super) fn auto_executes<Failure>(
    tools: &[McpToolConfig],
) -> Result<bool, MessagesMcpError<Failure>>
where
    Failure: StdError + Send + Sync + 'static,
{
    let references = tools
        .iter()
        .map(|tool| encoded(&tool.extra))
        .collect::<Result<Vec<Json>, MessagesMcpError<Failure>>>()?;
    Ok(should_auto_execute_tools(&references))
}

// the tools sent upstream: the listed MCP tools as Anthropic tools, then every non-gateway tool as sent
pub(super) fn tool_definitions<Failure>(
    fetched: &[McpTool],
    other: &[McpToolConfig],
) -> Result<Option<Vec<Json>>, MessagesMcpError<Failure>>
where
    Failure: StdError + Send + Sync + 'static,
{
    let mut tools = Vec::with_capacity(fetched.len().saturating_add(other.len()));
    for tool in fetched {
        tools.push(encoded(&mcp_tool_to_anthropic(tool)?)?);
    }
    for tool in other {
        tools.push(encoded(tool)?);
    }
    if tools.is_empty() {
        return Ok(None);
    }
    Ok(Some(tools))
}

fn encoded<Item, Failure>(value: &Item) -> Result<Json, MessagesMcpError<Failure>>
where
    Item: Serialize + ?Sized,
    Failure: StdError + Send + Sync + 'static,
{
    let payload = serde_json::to_value(value)?;
    let decoded = serde_json::from_value(payload)?;
    Ok(decoded)
}
