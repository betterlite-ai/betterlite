mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::mcp_toolset_storage::sql::MCPToolsetRepository;
use betterlite_config::sections::mcp_toolset_storage::table::ToolsetTable as _;
use betterlite_config::sections::mcp_toolset_storage::{
    MCPToolset, MCPToolsetStorageError, NewMCPToolsetRequest, ToolsetLookup,
    UpdateMCPToolsetRequest, create_mcp_toolset, list_mcp_toolsets, update_mcp_toolset,
};
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::McpToolsetStore;

// toolset_db.py's five calls over the proxy's one database; the repository borrows these handles for one call
pub struct ToolsetStore {
    pub db: Option<Arc<PostgresStore>>,
    pub availability: Arc<Availability>,
    pub publish: PublishChange<TableError>,
}

impl ToolsetStore {
    pub(crate) fn repository(&self) -> MCPToolsetRepository<'_> {
        let client = self.db.as_deref().map(|store| PrismaClient {
            writer: store,
            reader: store,
            availability: &self.availability,
        });
        MCPToolsetRepository {
            client,
            publish: Arc::clone(&self.publish),
        }
    }
}

#[async_trait]
impl McpToolsetStore for ToolsetStore {
    async fn create(
        &self,
        data: &NewMCPToolsetRequest,
        touched_by: &str,
    ) -> Result<MCPToolset, MCPToolsetStorageError> {
        create_mcp_toolset(&self.repository(), data, touched_by).await
    }

    async fn list(&self, toolset_ids: Option<&[String]>) -> Vec<MCPToolset> {
        // a reader-side list never answers Err: list_mcp_toolsets warns about the fault and answers no toolsets
        list_mcp_toolsets(&self.repository(), toolset_ids, false)
            .await
            .unwrap_or_default()
    }

    async fn get(&self, toolset_id: &str) -> ToolsetLookup {
        self.repository().get_mcp_toolset(toolset_id).await
    }

    async fn update(
        &self,
        data: &UpdateMCPToolsetRequest,
        touched_by: &str,
    ) -> Result<Option<MCPToolset>, MCPToolsetStorageError> {
        update_mcp_toolset(&self.repository(), data, touched_by).await
    }

    async fn delete(&self, toolset_id: &str) -> ToolsetLookup {
        self.repository().delete_mcp_toolset(toolset_id).await
    }
}
