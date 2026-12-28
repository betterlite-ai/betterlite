use crate::app::mcp::upstream::listing::Listing;
use betterlite_mcp::registry_reload::RegistryMutator;
use betterlite_mcp::registry_reload::owners::ToolOwnerInitialization as _;
use betterlite_mcp::registry_reload::ports::ToolListError;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_build::ServerBuilder;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::tool_listing::ListingRequest;
use betterlite_server_ops::server_registries::mcp::{
    McpRegistry,
    ports::{BoxedToolLister, ListedTools, ToolListerCell},
};
use std::sync::{Arc, Weak};
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;

struct Lister(Weak<Listing>);
impl BoxedToolLister for Lister {
    fn list_tools<'call>(&'call self, server: &'call MCPServer) -> ListedTools<'call> {
        Box::pin(async move {
            let listing = self
                .0
                .upgrade()
                .ok_or_else(|| ToolListError::Failed("MCP listing stopped".to_owned()))?;
            let request = ListingRequest::default();
            let mut context = McpContext::default();
            let result = listing.server_tools(server, &request, &mut context).await;
            let tools = result.map_err(|error| ToolListError::Failed(error.to_string()))?;
            serde_json::to_value(tools)
                .and_then(serde_json::from_value)
                .map_err(|error| ToolListError::Failed(error.to_string()))
        })
    }
}

// Config loading runs before the SDK exists. Finish the initial mapping once,
// then leave the same lister installed for subsequent registry reloads.
pub(super) async fn install(registry: &McpRegistry, listing: &Arc<Listing>) {
    registry
        .lister
        .lister
        .get_or_init(|| async {
            let lister: Arc<dyn BoxedToolLister> = Arc::new(Lister(Arc::downgrade(listing)));
            let parts = &registry.parts;
            let tasks = TaskTracker::new();
            // Wait for this initialization only. The registry tracks unrelated long-lived tasks.
            let installed = ToolListerCell {
                lister: OnceCell::new_with(Some(Arc::clone(&lister))),
            };
            RegistryMutator {
                builder: &ServerBuilder {
                    decryptor: parts.cipher.as_ref(),
                    env_cipher: parts.cipher.as_ref(),
                    fetcher: &parts.fetcher,
                    settings: &parts.discovery,
                    stdio: &parts.stdio,
                    slots: registry.slots.as_ref(),
                    prefixes: registry.prefixes.clone(),
                },
                registry: Arc::clone(&registry.servers),
                slots: Arc::clone(&registry.slots),
                owners: Arc::clone(&registry.owners),
                instructions: registry.instructions.as_ref(),
                tasks: tasks.clone(),
                lister: Arc::new(installed),
                tools: &parts.sink,
                rows: &parts.rows,
                dcr: &parts.dcr,
                caches: &parts.invalidator,
                client: parts.client.as_ref(),
                spec_fetcher: &parts.spec_fetcher,
                warned_shadowed: &parts.warned_shadowed,
                warned_capturing: &parts.warned_capturing,
            }
            .initialize_tool_owners();
            tasks.close();
            tasks.wait().await;
            lister
        })
        .await;
}
