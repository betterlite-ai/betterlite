use betterlite_mcp::tools::schemas::{
    McpTool, OpenAiTool, ResponsesTool, mcp_tool_to_openai, mcp_tool_to_responses_api,
};
use serde::{Deserialize, Serialize};

// _transform_mcp_tools_to_openai's target_format, "responses" unless the caller asks for chat
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTargetFormat {
    #[default]
    Responses,
    Chat,
}

// transform_mcp_tool_to_openai_tool and transform_mcp_tool_to_openai_responses_api_tool
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum McpOpenAiTool {
    Chat(OpenAiTool),
    Responses(ResponsesTool),
}

#[must_use]
pub fn transform_mcp_tools(tools: &[McpTool], target: ToolTargetFormat) -> Vec<McpOpenAiTool> {
    tools
        .iter()
        .map(|tool| match target {
            ToolTargetFormat::Chat => McpOpenAiTool::Chat(mcp_tool_to_openai(tool)),
            ToolTargetFormat::Responses => {
                McpOpenAiTool::Responses(mcp_tool_to_responses_api(tool))
            }
        })
        .collect()
}
