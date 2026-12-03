use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use serde::Deserialize;

use crate::api::responses_mcp_tool_selection::McpToolCall;

#[derive(Debug, Deserialize)]
pub struct ChatToolResponse {
    pub choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
pub struct ChatChoice {
    pub message: Option<ChatMessage>,
}

#[derive(Debug, Deserialize)]
pub struct ChatMessage {
    // These are the dumped provider calls consumed verbatim by B10122's Fields arm.
    pub tool_calls: Option<Vec<BTreeMap<String, Json>>>,
}

#[must_use]
// ast-grep-ignore: no-long-names
pub fn extract_tool_calls_from_chat_response(response: &ChatToolResponse) -> Vec<McpToolCall> {
    response
        .choices
        .iter()
        .filter_map(|choice| choice.message.as_ref())
        .flat_map(|message| message.tool_calls.iter().flatten())
        .cloned()
        .map(McpToolCall::Fields)
        .collect()
}
