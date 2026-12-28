use crate::app::mcp::upstream::listing::Listing;
use betterlite_mcp::{
    registry_reload::ports::ToolListError,
    request_context::McpContext,
    server_record::MCPServer,
    server_utils::prefixes::{iter_known_server_prefixes, match_known_server_prefix},
};
use betterlite_server_mcp::mcp::tool_listing::ListingRequest;
use betterlite_server_ops::server_registries::mcp::{
    McpRegistry,
    ports::{BoxedToolLister, ListedTools},
};
use std::sync::{Arc, PoisonError, Weak};

struct Lister(Weak<Listing>);

impl BoxedToolLister for Lister {
    fn list_tools<'call>(&'call self, server: &'call MCPServer) -> ListedTools<'call> {
        Box::pin(async move {
            let listing = self
                .0
                .upgrade()
                .ok_or_else(|| ToolListError::Failed("MCP listing stopped".to_owned()))?;
            let tools = listing
                .server_tools(
                    server,
                    &ListingRequest::default(),
                    &mut McpContext::default(),
                )
                .await
                .map_err(|error| ToolListError::Failed(error.to_string()))?;
            serde_json::to_value(tools)
                .and_then(serde_json::from_value)
                .map_err(|error| ToolListError::Failed(error.to_string()))
        })
    }
}

// Config loading runs before the SDK exists. Finish the initial mapping once,
// then leave the same lister installed for subsequent registry reloads.
pub(super) async fn install(registry: &McpRegistry, listing: &Arc<Listing>) {
    registry.lister.lister.get_or_init(|| async {
        let lister: Arc<dyn BoxedToolLister> = Arc::new(Lister(Arc::downgrade(listing)));
        let servers: Vec<_> = {
            let live=registry.servers.read().await;
            live.get_registry().into_iter().cloned().collect()
        };
        for server in servers {
            let deferred = registry.slots.slot_exists(&server.fields.server_id);
            if deferred || server.needs_user_oauth_token() {
                continue;
            }
            if let Err(error) = record(registry, lister.as_ref(), &server).await {
                tracing::warn!(%error, server = %server.fields.name, "MCP startup listing failed");
            }
        }
        lister
    }).await;
}
async fn record(
    registry: &McpRegistry,
    lister: &dyn BoxedToolLister,
    server: &MCPServer,
) -> Result<(), ToolListError> {
    let tools = lister.list_tools(server).await?;
    let known = iter_known_server_prefixes(server, &registry.prefixes);
    let mut owners = registry
        .owners
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    for tool in tools {
        let name = &server.fields.name;
        if let Some((_, bare)) = match_known_server_prefix(&tool.name, &known, &registry.prefixes) {
            owners.mapping.insert(bare, name.clone());
        }
        owners.mapping.insert(tool.name, name.clone());
    }
    Ok(())
}
