use std::collections::BTreeMap;
use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_mcp::server_record::MCPServer;

// global_mcp_server_manager.get_registry().values()
pub trait McpServerRegistry: Send + Sync {
    fn registered_servers(&self) -> Vec<MCPServer>;
}

// get_toolset_by_name_cached, gated the way _toolset_exists gates it on prisma_client
#[async_trait]
pub trait ToolsetCatalog: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    fn has_database(&self) -> bool;

    async fn toolset_by_name_cached(&self, name: &str) -> Result<Option<MCPToolset>, Self::Error>;
}

// resolve_toolset_tool_permissions: server id to the tool names its toolsets grant
#[async_trait]
pub trait ToolsetPermissionSource: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    async fn resolve_toolset_permissions(
        &self,
        toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, Self::Error>;
}
