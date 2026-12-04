use betterlite_models::decisions::Json;
use serde::Serialize;

use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::McpToolCall;

// the Anthropic block type the loop executes and the message keys it rebuilds
pub(super) const TOOL_USE: &str = "tool_use";
const CONTENT: &str = "content";
const TYPE: &str = "type";

// _get_response_content: a non-list content yields no blocks, and blocks that are not objects are dropped
#[must_use]
pub(super) fn response_content(response: &Json) -> Vec<Json> {
    let Some(Json::List(blocks)) = response_field(response, CONTENT) else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|block| matches!(block, Json::Object(_)))
        .cloned()
        .collect()
}

// _get_stop_reason: only a string stop_reason counts
#[must_use]
pub(super) fn stop_reason(response: &Json) -> Option<&str> {
    let Some(Json::Text(reason)) = response_field(response, "stop_reason") else {
        return None;
    };
    Some(reason.as_str())
}

// both readers take one field of the response, and only an object response has fields
fn response_field<'response>(response: &'response Json, key: &str) -> Option<&'response Json> {
    let Json::Object(fields) = response else {
        return None;
    };
    fields.get(key)
}

// _extract_tool_use_blocks, each block as the call detail extractor reads it
#[must_use]
pub(super) fn tool_use_calls(response: &Json) -> Vec<McpToolCall> {
    response_content(response)
        .into_iter()
        .filter_map(as_tool_call)
        .collect()
}

fn as_tool_call(block: Json) -> Option<McpToolCall> {
    let Json::Object(entries) = block else {
        return None;
    };
    if !matches!(entries.get(TYPE), Some(Json::Text(kind)) if kind == TOOL_USE) {
        return None;
    }
    Some(McpToolCall::Fields(entries.into_iter().collect()))
}

// The messages one provider call sends: the caller's turns as sent, plus the generated turns, which become JSON only at the entry boundary.
pub(super) struct MessageList {
    caller: Vec<Json>,
    generated: Vec<GeneratedMessage>,
}

impl MessageList {
    #[must_use]
    pub(super) const fn new(caller: Vec<Json>) -> Self {
        Self {
            caller,
            generated: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, message: GeneratedMessage) {
        self.generated.push(message);
    }

    pub(super) fn encode(&self) -> Result<Vec<Json>, serde_json::Error> {
        let mut messages = self.caller.clone();
        for message in &self.generated {
            messages.push(serde_json::from_value(serde_json::to_value(message)?)?);
        }
        Ok(messages)
    }
}

// The turns the loop generates, in AnthropicMessagesUserMessageParam's and AnthropicMessagesToolResultParam's shapes.
#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub(super) enum GeneratedMessage {
    Assistant { content: Vec<Json> },
    User { content: Vec<ToolResultBlock> },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ToolResultBlock {
    ToolResult {
        tool_use_id: String,
        content: String,
    },
}

// the assistant turn the loop appends: the whole content list as the model emitted it
#[must_use]
pub(super) fn assistant_message(response: &Json) -> GeneratedMessage {
    GeneratedMessage::Assistant {
        content: response_content(response),
    }
}

// _build_tool_result_message: one tool_result block per executed call, with its text result
#[must_use]
pub(super) fn tool_result_message(results: &[McpToolResult]) -> GeneratedMessage {
    GeneratedMessage::User {
        content: results
            .iter()
            .map(|result| ToolResultBlock::ToolResult {
                tool_use_id: result.tool_call_id.clone().unwrap_or_default(),
                content: result.result.clone(),
            })
            .collect(),
    }
}
