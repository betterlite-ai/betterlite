use betterlite_context::call_context::CallState;
use betterlite_mcp::tools::schemas::OpenAiTool;
use betterlite_openai::chat::{ChatMessage, ToolCall};
use betterlite_prompts::arguments::json::Object;
use serde::{Deserialize, Serialize};
use serde_with::{DefaultOnNull, serde_as};

use crate::api::responses_mcp_discovery::records::{DiscoveryRequest, ResponsesMcpDiscoveryResult};
use crate::api::responses_mcp_selection::records::{McpPermissionContext, SelectionDiagnostic};
use crate::api::responses_mcp_selection::tools::McpToolConfig;

#[serde_as]
#[derive(Debug, Clone, Deserialize)]
pub struct ChatMcpPlansInput<Auth> {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Option<Vec<McpToolConfig>>,
    pub request: DiscoveryRequest<Auth>,
    pub permission_context: Option<McpPermissionContext>,
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull")]
    pub stream: bool,
    pub mock_tool_calls: Option<Vec<ToolCall>>,
    // Provider options not interpreted by MCP remain unchanged for the chat dispatcher.
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull")]
    pub parameters: Object,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum PlannedTool {
    Discovered(OpenAiTool),
    Native(McpToolConfig),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitialCall {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Option<Vec<PlannedTool>>,
    pub stream: bool,
    #[serde(rename = "_skip_mcp_handler")]
    pub skip_mcp_handler: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mock_tool_calls: Option<Vec<ToolCall>>,
    #[serde(flatten)]
    pub parameters: Object,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CallMode {
    Direct,
    Metadata,
    Execute,
}

#[derive(Debug)]
pub struct ChatMcpPlansResult<Auth> {
    pub initial: InitialCall,
    pub request: DiscoveryRequest<Auth>,
    pub follow_up: Option<InitialCall>,
    pub mode: CallMode,
    pub openai_tools: Vec<OpenAiTool>,
    pub discovery: Option<ResponsesMcpDiscoveryResult<Auth>>,
    pub call_state: CallState,
    pub diagnostics: Vec<SelectionDiagnostic>,
}

#[derive(Debug, Clone, Copy)]
pub enum InitialReply {
    Completion,
    Stream,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialAction {
    Return,
    AttachMetadata,
    RunTools,
}

impl<Auth> ChatMcpPlansResult<Auth> {
    #[must_use]
    pub fn after_initial(&self, reply: InitialReply) -> InitialAction {
        match reply {
            InitialReply::Other => InitialAction::Return,
            InitialReply::Completion | InitialReply::Stream if self.mode == CallMode::Direct => {
                InitialAction::Return
            }
            InitialReply::Completion | InitialReply::Stream if self.mode == CallMode::Metadata => {
                InitialAction::AttachMetadata
            }
            InitialReply::Completion if self.initial.stream => InitialAction::AttachMetadata,
            InitialReply::Stream if !self.initial.stream => InitialAction::Return,
            InitialReply::Completion | InitialReply::Stream => InitialAction::RunTools,
        }
    }
}
