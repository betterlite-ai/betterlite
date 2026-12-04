use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use tokio_util::sync::CancellationToken;

use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_execute::records::CallContext;
use crate::api::responses_mcp_execute::{ResponsesMcpExecute, ResponsesMcpExecuteInput};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;

#[async_trait]
pub trait ToolExecutor: Send + Sync {
    async fn execute_tools(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError>;
}

#[async_trait]
impl ToolExecutor for ResponsesMcpExecute<'_> {
    async fn execute_tools(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError> {
        Ok(self.execute(input).await?.tool_results)
    }
}

// ast-grep-ignore: no-long-names
pub struct ResponsesMcpStreamLoopInput<'call> {
    pub round: ResponsesMcpStreamRound,
    pub executor: Arc<dyn ToolExecutor + 'call>,
    pub context: CallContext,
    pub limits: ApiLimits,
    pub timeout: Duration,
    pub cancellation: CancellationToken,
}

// ast-grep-ignore: no-long-names
pub struct ResponsesMcpStreamLoopResult {
    pub event: ResponsesAPIStreamingResponse,
}
