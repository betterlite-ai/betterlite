use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::servers::SharedRegistry;

use super::ports::{CallLog, ToolCallMetadata};

// LiteLLM's _stamp_mcp_tool_metadata: the registered server name, or the requested id when no record matches
pub async fn stamp_mcp_tool_metadata(
    registry: &SharedRegistry,
    log: &dyn CallLog,
    server_id: &str,
    tool_name: &str,
) {
    let server_name = {
        let guard = registry.read().await;
        guard
            .server_by_id(server_id, None)
            .or_else(|| guard.server_by_name(server_id, None))
            .map_or_else(|| server_id.to_owned(), |server| server.fields.name.clone())
    };
    log.stamp_tool_metadata(&ToolCallMetadata {
        name: tool_name.to_owned(),
        mcp_server_name: server_name,
    });
}
