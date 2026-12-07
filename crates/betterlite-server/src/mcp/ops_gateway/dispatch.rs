mod call;
mod details;
mod discover;
mod listings;

use std::sync::Arc;

use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;

use self::call::{authorized_operation, execute_call};
use self::details::{ListingKind, get_prompt_operation, listing, read_resource_operation};
use self::discover::{discovery_capabilities, discovery_result};
use self::listings::list_tools_result;
use crate::mcp::ops_gateway::backend::GatewayBackend;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::{GatewayError, tool_call_failure};
use crate::mcp::ops_gateway::operation::{GatewayOperation, ProgressSink};
use crate::mcp::ops_gateway::results::GatewayResult;

// LiteLLM's GatewayOperations: the adapter-built collaborators plus the dispatch settings
pub struct GatewayOperations<Backend> {
    backend: Backend,
    configured: Vec<SpecVersion>,
    prefixes: PrefixPolicy,
    host_progress_callback: Option<Arc<dyn ProgressSink>>,
}

impl<Backend> GatewayOperations<Backend> {
    #[must_use]
    pub fn new(backend: Backend, configured: Vec<SpecVersion>, prefixes: PrefixPolicy) -> Self {
        Self {
            backend,
            configured,
            prefixes,
            host_progress_callback: None,
        }
    }

    // LiteLLM's GatewayOperations(host_progress_callback): the transport's callback forwards progress to the client
    #[must_use]
    pub fn with_host_progress_callback(mut self, callback: Arc<dyn ProgressSink>) -> Self {
        self.host_progress_callback = Some(callback);
        self
    }

    pub async fn execute(
        &self,
        operation: GatewayOperation,
        context: &OperationContext,
    ) -> Result<GatewayResult, GatewayError>
    where
        Backend: GatewayBackend,
    {
        match operation {
            GatewayOperation::Discover => {
                let capabilities = discovery_capabilities(self, context).await?;
                Ok(discovery_result(&self.configured, context, capabilities))
            }
            GatewayOperation::Authorized(call) => Ok(GatewayResult::ToolCall(
                authorized_operation(self, &call, context).await?,
            )),
            GatewayOperation::ListTools => Ok(GatewayResult::ListTools(
                list_tools_result(self, context, true).await?,
            )),
            // _execute_mcp_server_tool_call: every failure becomes an isError result, never an error
            GatewayOperation::CallTool(params) => {
                match execute_call(self, &params, context).await {
                    Ok(result) => Ok(GatewayResult::ToolCall(result)),
                    Err(error) => Ok(GatewayResult::ToolCall(tool_call_failure(&error))),
                }
            }
            GatewayOperation::ListPrompts => listing(self, ListingKind::Prompts, context).await,
            GatewayOperation::GetPrompt(params) => {
                get_prompt_operation(self, params, context).await
            }
            GatewayOperation::ListResources => listing(self, ListingKind::Resources, context).await,
            GatewayOperation::ListResourceTemplates => {
                listing(self, ListingKind::Templates, context).await
            }
            GatewayOperation::ReadResource(url) => {
                read_resource_operation(self, url, context).await
            }
        }
    }
}
