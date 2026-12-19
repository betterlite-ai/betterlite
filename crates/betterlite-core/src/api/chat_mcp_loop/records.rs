use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_mcp::tools::schemas::OpenAiTool;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat::response::ChatUsage;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};

use crate::api::chat_mcp_plans::records::InitialCall;
use crate::api::responses_mcp_execute::records::CallContext;
use crate::api::responses_parameters::mcp_headers::McpHeaders;

use super::error::ChatMcpError;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Completion {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<Choice>,
    #[serde(default)]
    pub usage: ChatUsage,
    // Provider response fields are forwarded without being interpreted by the loop.
    #[serde(flatten)]
    pub extra: Object,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Choice {
    pub index: u32,
    pub message: ChatMessage,
    pub finish_reason: Option<String>,
    // Choice logprobs and extensions belong to the provider.
    #[serde(flatten)]
    pub extra: Object,
}

pub enum ChatMcpLoopResult<'stream> {
    Completion(Box<Completion>),
    Stream(BoxStream<'stream, Result<StreamChunk, ChatMcpError>>),
    Other(Json),
}

#[derive(Clone, Copy)]
pub struct ExecutionContext<'call> {
    pub tool_server_map: &'call BTreeMap<String, String>,
    pub headers: &'call McpHeaders,
    pub context: &'call CallContext,
}

pub struct ChatMcpLoopInput<'call> {
    pub initial: ChatMcpLoopResult<'call>,
    pub follow_up: &'call InitialCall,
    pub openai_tools: &'call [OpenAiTool],
    pub execution: ExecutionContext<'call>,
}

#[async_trait]
pub trait CompletionTransport: Send + Sync {
    async fn complete(
        &self,
        call: &InitialCall,
    ) -> Result<ChatMcpLoopResult<'static>, ChatMcpError>;
}
