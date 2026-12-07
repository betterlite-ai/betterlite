mod call;
mod details;
mod discover;
mod listings;

use std::sync::Arc;

use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;

use self::details::ListingKind;
use self::discover::discovery_result;
use crate::mcp::ops_gateway::backend::GatewayBackend;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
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
}

impl<Backend: GatewayBackend> GatewayOperations<Backend> {
    pub async fn execute(
        &self,
        operation: GatewayOperation,
        context: &OperationContext,
    ) -> Result<GatewayResult, GatewayError> {
        match operation {
            GatewayOperation::Discover => {
                let capabilities = self.discovery_capabilities(context).await?;
                Ok(discovery_result(&self.configured, context, capabilities))
            }
            GatewayOperation::Authorized(call) => self.authorized_operation(&call, context).await,
            GatewayOperation::ListTools => Ok(GatewayResult::ListTools(
                self.list_tools_result(context, true).await?,
            )),
            GatewayOperation::CallTool(params) => {
                Ok(self.call_tool_operation(&params, context).await)
            }
            GatewayOperation::ListPrompts => self.listing(ListingKind::Prompts, context).await,
            GatewayOperation::GetPrompt(params) => self.get_prompt_operation(params, context).await,
            GatewayOperation::ListResources => self.listing(ListingKind::Resources, context).await,
            GatewayOperation::ListResourceTemplates => {
                self.listing(ListingKind::Templates, context).await
            }
            GatewayOperation::ReadResource(url) => self.read_resource_operation(url, context).await,
        }
    }
}
