use betterlite_mcp::tools::schemas::OpenAiTool;
use betterlite_openai::chat::ToolCall;
use betterlite_prompts::arguments::json::Object;
use serde::Serialize;

use crate::api::responses_mcp_results::McpToolResult;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct McpMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_list_tools: Option<Vec<OpenAiTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_call_results: Option<Vec<McpToolResult>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProviderFields {
    #[serde(flatten)]
    pub metadata: McpMetadata,
    // Fields belonging to the provider are retained when the MCP keys are updated.
    #[serde(flatten)]
    pub extra: Object,
}

pub enum MetadataTarget<'response> {
    Messages(&'response mut [Option<ProviderFields>]),
    Stream(&'response mut Option<McpMetadata>),
    Other,
}

pub fn add_metadata(target: MetadataTarget<'_>, metadata: &McpMetadata) {
    match target {
        MetadataTarget::Other => {}
        MetadataTarget::Stream(hidden) => {
            if metadata.mcp_list_tools.is_some()
                || metadata.mcp_tool_calls.is_some()
                || metadata.mcp_call_results.is_some()
            {
                *hidden = Some(metadata.clone());
            }
        }
        MetadataTarget::Messages(messages) => {
            for fields in messages.iter_mut().flatten() {
                if let Some(tools) = &metadata.mcp_list_tools {
                    fields.metadata.mcp_list_tools = Some(tools.clone());
                }
                if let Some(calls) = &metadata.mcp_tool_calls {
                    fields.metadata.mcp_tool_calls = Some(calls.clone());
                }
                if let Some(results) = &metadata.mcp_call_results {
                    fields.metadata.mcp_call_results = Some(results.clone());
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ChunkPhase {
    First,
    Final,
}

pub fn add_chunk_metadata(
    messages: &mut [Option<ProviderFields>],
    metadata: &McpMetadata,
    phase: ChunkPhase,
) {
    let selected = match phase {
        ChunkPhase::First => McpMetadata {
            mcp_list_tools: metadata.mcp_list_tools.clone(),
            mcp_tool_calls: None,
            mcp_call_results: None,
        },
        ChunkPhase::Final => McpMetadata {
            mcp_list_tools: None,
            mcp_tool_calls: metadata.mcp_tool_calls.clone(),
            mcp_call_results: metadata.mcp_call_results.clone(),
        },
    };
    add_metadata(MetadataTarget::Messages(messages), &selected);
}
