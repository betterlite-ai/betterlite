use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::chat::{FunctionCall, Role, ToolCall};
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Number;

use crate::app::inference::completion_target::CompletionError;
use crate::usage_ai_chat::messages::ChatMessage;
use crate::usage_ai_chat::model::{ModelReply, ModelRequest, ModelToolCall};
use crate::usage_ai_chat::tools::ToolDefinition;

#[derive(Serialize)]
struct Arguments<'request> {
    model: &'request str,
    messages: Vec<Message<'request>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'request [ToolDefinition]>,
    temperature: Number,
    stream: bool,
}

#[derive(Serialize)]
struct Message<'request> {
    role: Role,
    content: Option<&'request str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'request str>,
}

impl<'message> From<&'message ChatMessage> for Message<'message> {
    fn from(message: &'message ChatMessage) -> Self {
        let (role, content) = match message {
            ChatMessage::System { content } => (Role::System, content),
            ChatMessage::User { content } => (Role::User, content),
            ChatMessage::Assistant { content } => (Role::Assistant, content),
            ChatMessage::AssistantToolCalls {
                content,
                tool_calls,
            } => {
                return Self {
                    role: Role::Assistant,
                    content: content.as_deref(),
                    tool_calls: Some(function_calls(tool_calls)),
                    tool_call_id: None,
                };
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => {
                return Self {
                    role: Role::Tool,
                    content: Some(content),
                    tool_calls: None,
                    tool_call_id: Some(tool_call_id),
                };
            }
        };
        Self {
            role,
            content: Some(content),
            tool_calls: None,
            tool_call_id: None,
        }
    }
}

fn function_calls(calls: &[ModelToolCall]) -> Vec<ToolCall> {
    calls
        .iter()
        .map(|call| ToolCall {
            id: call.id.clone(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: Some(call.name.clone()),
                arguments: call.arguments.clone(),
            },
            passthrough: IndexMap::new(),
        })
        .collect()
}

pub(super) fn arguments(
    request: &ModelRequest<'_>,
    stream: bool,
) -> Result<RequestMap, CompletionError> {
    let args = Arguments {
        model: request.model,
        messages: request.messages.iter().map(Message::from).collect(),
        tools: request.tools,
        temperature: request.temperature.to_string().parse()?,
        stream,
    };
    Ok(serde_json::from_value(serde_json::to_value(args)?)?)
}

pub(super) fn reply(outcome: CallOutcome) -> Result<ModelReply, CompletionError> {
    let CallOutcome::Response(body) = outcome else {
        return Err(CompletionError::Unexpected);
    };
    let response: ChatResponse = serde_json::from_value(serde_json::to_value(body)?)?;
    let choice = response
        .choices
        .into_iter()
        .next()
        .ok_or(CompletionError::Unexpected)?;
    let tool_calls = choice
        .message
        .tool_calls
        .into_iter()
        .flatten()
        .map(|call| ModelToolCall {
            id: call.id,
            name: call.function.name.unwrap_or_default(),
            arguments: call.function.arguments,
        })
        .collect();
    Ok(ModelReply {
        content: choice.message.content,
        tool_calls,
    })
}
