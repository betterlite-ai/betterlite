use async_trait::async_trait;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::registry::table::EMPTY_ROW;
use betterlite_mcp::registry_reload::cleanup::ToolRoutingCleanup as _;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::registry_reload::mutation::RegistryMutations as _;
use betterlite_server_mcp::mcp::server_admin::ports::McpRegistryAdmin;
use betterlite_server_mcp::mcp::server_writes::DeletedServer;

use super::McpRegistry;

// The admin routes' add_server, update_server, remove_server and reload over the one registry every reader holds
#[async_trait]
impl McpRegistryAdmin for McpRegistry {
    async fn add(&self, server: &McpServerTable) -> Result<(), MutationError> {
        let builder = self.builder();
        self.mutator(&builder, &self.parts.rows).add(server).await
    }

    async fn update(&self, server: &McpServerTable) -> Result<(), MutationError> {
        let builder = self.builder();
        self.mutator(&builder, &self.parts.rows)
            .update(server)
            .await
    }

    async fn remove(&self, server: &DeletedServer) -> Result<(), MutationError> {
        // remove_server reads only the row's server_id and server_name, the two values the delete hands back
        let mut row = EMPTY_ROW;
        row.server_id.clone_from(&server.server_id);
        row.server_name.clone_from(&server.server_name);
        let builder = self.builder();
        self.mutator(&builder, &self.parts.rows).remove(&row).await;
        Ok(())
    }

    async fn reload(&self) -> Result<(), MutationError> {
        let builder = self.builder();
        self.mutator(&builder, &self.parts.rows)
            .reload_and_prune_owners()
            .await
    }
}
