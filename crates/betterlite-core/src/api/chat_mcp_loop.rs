use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use futures_util::StreamExt as _;
use tokio::time::timeout;

use crate::api::api_boundaries::{ApiBoundariesInput, ItemsBoundary, JsonBoundary};
// ast-grep-ignore: no-long-names
use crate::api::chat_mcp_followup::create_follow_up_messages_for_chat as followup_messages;
use crate::api::chat_mcp_plans::metadata::McpMetadata;
use crate::api::chat_mcp_plans::records::InitialCall;
use crate::api::responses_mcp_execute::chat::ChatToolResponse;
// ast-grep-ignore: no-long-names
use crate::api::responses_mcp_execute::chat::extract_tool_calls_from_chat_response as chat_calls;
use crate::api::responses_mcp_execute::{ResponsesMcpExecute, ResponsesMcpExecuteInput};
use crate::api::responses_mcp_results::McpToolResult;

use self::error::ChatMcpError;
use self::metadata::{chunk_metadata, completion_metadata};
use self::records::{
    ChatMcpLoopInput, ChatMcpLoopResult, Completion, CompletionTransport, ExecutionContext,
};
use self::stream::LoopStream;

pub mod error;
mod metadata;
pub mod records;
mod stream;
mod tests;

pub struct ChatMcpLoop<'service> {
    pub transport: &'service dyn CompletionTransport,
    pub executor: ResponsesMcpExecute<'service>,
    pub counter: &'service CollectedCounter,
    pub clock: fn() -> i64,
    pub timeout: Duration,
}

impl<'service> ChatMcpLoop<'service> {
    pub async fn run<'call>(
        self,
        input: ChatMcpLoopInput<'call>,
    ) -> Result<ChatMcpLoopResult<'call>, ChatMcpError>
    where
        'service: 'call,
    {
        match input.initial {
            ChatMcpLoopResult::Completion(mut response) => {
                let mut metadata = McpMetadata {
                    mcp_list_tools: (!input.openai_tools.is_empty())
                        .then(|| input.openai_tools.to_vec()),
                    mcp_tool_calls: None,
                    mcp_call_results: None,
                };
                if !input.follow_up.stream {
                    self.execute(&response, input.execution, &mut metadata)
                        .await?;
                    if let Some(results) = &metadata.mcp_call_results {
                        let call = self.followup(input.follow_up, &response, results)?;
                        let reply = timeout(self.timeout, self.transport.complete(&call)).await??;
                        return attach(reply, metadata);
                    }
                }
                completion_metadata(&mut response, &metadata)?;
                Ok(ChatMcpLoopResult::Completion(response))
            }
            ChatMcpLoopResult::Stream(initial) if input.follow_up.stream => {
                Ok(ChatMcpLoopResult::Stream(LoopStream::start(
                    self,
                    initial,
                    input.follow_up,
                    input.execution,
                    input.openai_tools,
                )))
            }
            ChatMcpLoopResult::Stream(initial) => Ok(ChatMcpLoopResult::Stream(initial)),
            ChatMcpLoopResult::Other(value) => Ok(ChatMcpLoopResult::Other(value)),
        }
    }

    async fn execute(
        &self,
        response: &Completion,
        execution: ExecutionContext<'_>,
        metadata: &mut McpMetadata,
    ) -> Result<(), ChatMcpError> {
        let encoded = serde_json::to_vec(response)?;
        self.executor
            .limits
            .check(ApiBoundariesInput::Json(JsonBoundary {
                known_bytes: encoded.len(),
            }))?;
        let tool_response: ChatToolResponse = serde_json::from_slice(&encoded)?;
        let calls = chat_calls(&tool_response);
        if calls.is_empty() {
            return Ok(());
        }
        metadata.mcp_tool_calls = Some(
            response
                .choices
                .iter()
                .flat_map(|choice| choice.message.tool_calls.iter().flatten())
                .cloned()
                .collect(),
        );
        let result = timeout(
            self.timeout,
            self.executor.execute(&ResponsesMcpExecuteInput {
                tool_server_map: execution.tool_server_map,
                tool_calls: &calls,
                headers: execution.headers,
                context: execution.context,
            }),
        )
        .await??;
        metadata.mcp_call_results =
            (!result.tool_results.is_empty()).then_some(result.tool_results);
        Ok(())
    }

    fn followup(
        &self,
        base: &InitialCall,
        response: &Completion,
        results: &[McpToolResult],
    ) -> Result<InitialCall, ChatMcpError> {
        let original: Vec<Json> = serde_json::from_value(serde_json::to_value(&base.messages)?)?;
        let assistant: ChatResponse = serde_json::from_value(serde_json::to_value(response)?)?;
        let messages = followup_messages(&original, &assistant, results)?;
        self.executor
            .limits
            .check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: messages.len(),
            }))?;
        let mut call = base.clone();
        let encoded = serde_json::to_vec(&messages)?;
        self.executor
            .limits
            .check(ApiBoundariesInput::Json(JsonBoundary {
                known_bytes: encoded.len(),
            }))?;
        call.messages = serde_json::from_slice(&encoded)?;
        call.mock_tool_calls = None;
        call.skip_mcp_handler = true;
        call.parameters.shift_remove("_skip_mcp_handler");
        Ok(call)
    }
}

fn attach<'stream>(
    reply: ChatMcpLoopResult<'stream>,
    metadata: McpMetadata,
) -> Result<ChatMcpLoopResult<'stream>, ChatMcpError> {
    match reply {
        ChatMcpLoopResult::Completion(mut response) => {
            completion_metadata(&mut response, &metadata)?;
            Ok(ChatMcpLoopResult::Completion(response))
        }
        ChatMcpLoopResult::Stream(stream) => Ok(ChatMcpLoopResult::Stream(
            stream
                .map(move |item| {
                    let mut chunk = item?;
                    if chunk
                        .choices
                        .first()
                        .is_some_and(|choice| choice.finish_reason.is_some())
                    {
                        chunk_metadata(&mut chunk, &metadata)?;
                    }
                    Ok(chunk)
                })
                .boxed(),
        )),
        ChatMcpLoopResult::Other(value) => Ok(ChatMcpLoopResult::Other(value)),
    }
}
