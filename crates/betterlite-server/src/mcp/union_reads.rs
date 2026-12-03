use betterlite_config::sections::mcp_toolset_storage::table::ToolsetTable;
use betterlite_config::sections::mcp_toolset_storage::{
    MCPToolset, MCPToolsetStorageError, list_mcp_toolsets,
};
// ast-grep-ignore: no-long-names - B4711 names this public store entry point
use betterlite_db::mcp::table_access::get_active_submitted_mcp_server_ids_for_user;
use betterlite_db::mcp::table_access::types::{McpServerAccess, McpTableError};
use betterlite_mcp::allowed_union::{ToolRef, ToolsetRow, UnionError, UnionReads};
mod tests;

pub struct LiveUnionReads<'store, Servers, Tools> {
    pub submitted: Option<&'store Servers>,
    pub toolsets: Option<&'store Tools>,
}
impl<Servers: McpServerAccess, Tools: ToolsetTable> UnionReads
    for LiveUnionReads<'_, Servers, Tools>
{
    fn has_database(&self) -> bool {
        self.toolsets.is_some()
    }
    async fn submitted_server_ids(&self, user_id: &str) -> Result<Vec<String>, UnionError> {
        let Some(store) = self.submitted else {
            return Ok(Vec::new());
        };
        map_submitted(get_active_submitted_mcp_server_ids_for_user(store, user_id).await)
    }
    async fn toolsets(
        &self,
        ids: &[String],
        use_writer: bool,
    ) -> Result<Vec<ToolsetRow>, UnionError> {
        let Some(table) = self.toolsets else {
            return Ok(Vec::new());
        };
        map_toolsets(list_mcp_toolsets(table, Some(ids), use_writer).await)
    }
}
fn map_submitted(result: Result<Vec<String>, McpTableError>) -> Result<Vec<String>, UnionError> {
    match result {
        Ok(ids) => Ok(ids),
        Err(error) => Err(UnionError::Failed(error.to_string())),
    }
}
fn map_toolsets(
    result: Result<Vec<MCPToolset>, MCPToolsetStorageError>,
) -> Result<Vec<ToolsetRow>, UnionError> {
    let rows = result.map_err(|error| UnionError::Failed(error.to_string()))?;
    Ok(rows
        .into_iter()
        .map(|row| ToolsetRow {
            tools: row
                .tools
                .into_iter()
                .map(|tool| ToolRef {
                    server_id: tool.server_id,
                    tool_name: tool.tool_name,
                })
                .collect(),
        })
        .collect())
}
