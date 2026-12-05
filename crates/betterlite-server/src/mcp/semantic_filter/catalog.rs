use async_trait::async_trait;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::wire_compat::result_conversion::GatewayTool;

use crate::mcp::tool_listing::ToolListing;
use crate::mcp::tool_listing::fetch::ToolFetcher;

// the registry view LiteLLM's build_router_from_mcp_registry reads: every server id, then its tools with no auth
#[async_trait]
pub trait ToolCatalog: Send + Sync {
    async fn server_ids(&self) -> Vec<String>;

    async fn tools_for_server(&self, server_id: &str) -> Vec<GatewayTool>;
}

#[async_trait]
impl<F, I> ToolCatalog for ToolListing<F, I>
where
    F: ToolFetcher + Send,
    I: ServerInstructions + Send + Sync,
{
    async fn server_ids(&self) -> Vec<String> {
        self.registry
            .read()
            .await
            .get_all_mcp_server_ids()
            .into_iter()
            .collect()
    }

    async fn tools_for_server(&self, server_id: &str) -> Vec<GatewayTool> {
        ToolListing::get_tools_for_server(self, server_id).await
    }
}
