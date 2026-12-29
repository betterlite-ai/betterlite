use crate::app::mcp::upstream::listing::Listing;
use betterlite_mcp::faults::list_outcomes::ListCarrier;
use betterlite_mcp::registry_reload::RegistryMutator;
use betterlite_mcp::registry_reload::owners::ToolOwnerInitialization as _;
use betterlite_mcp::registry_reload::ports::ToolListError;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_build::ServerBuilder;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_server_mcp::mcp::tool_listing::{ListingRequest, error::ListingError};
use betterlite_server_ops::server_registries::mcp::{
    McpRegistry,
    ports::{BoxedToolLister, ListedTools},
};
use std::sync::{Arc, Weak};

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
            let tools = result.map_err(failure)?;
            let encoded = serde_json::to_value(tools)?;
            Ok(serde_json::from_value(encoded)?)
        })
    }
}

pub(super) fn failure(error: ListingError) -> ToolListError<ListingError> {
    let ListingError::Failed { carrier, source } = error;
    let ListCarrier::UpstreamAuth {
        status_code,
        www_authenticate,
        server_name,
    } = carrier
    else {
        return ToolListError::Listing(ListingError::Failed { carrier, source });
    };
    ToolListError::UpstreamAuth(UpstreamAuthError {
        status_code,
        www_authenticate,
        server_name,
    })
}

// Config loading precedes SDK setup, so initial discovery shares the reload lister.
pub(super) fn install(registry: &McpRegistry, listing: &Arc<Listing>) {
    let lister = Arc::new(Lister(Arc::downgrade(listing)));
    start_discovery(registry, lister);
}

pub(super) fn start_discovery(registry: &McpRegistry, lister: Arc<dyn BoxedToolLister>) {
    if registry.lister.lister.set(lister).is_err() {
        return;
    }
    let parts = &registry.parts;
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
        tasks: parts.tasks.clone(),
        lister: Arc::clone(&registry.lister),
        tools: &registry.registrations,
        rows: &parts.rows,
        dcr: &parts.dcr,
        caches: &parts.invalidator,
        client: parts.client.as_ref(),
        spec_fetcher: &parts.spec_fetcher,
        warned_shadowed: &parts.warned_shadowed,
        warned_capturing: &parts.warned_capturing,
    }
    .initialize_tool_owners();
}
