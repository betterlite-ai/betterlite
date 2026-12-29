use crate::app::mcp::upstream::listing::Listing;
use betterlite_mcp::faults::list_outcomes::ListCarrier;
use betterlite_mcp::registry_reload::ports::ToolListError;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_server_mcp::mcp::tool_listing::{ListingRequest, error::ListingError};
use betterlite_server_ops::server_registries::mcp::{
    McpRegistry,
    ports::{BoxedToolLister, ListedTools},
};
use std::sync::{Arc, Weak};
use tokio::runtime::Handle;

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
    match error {
        ListingError::Failed {
            carrier:
                ListCarrier::UpstreamAuth {
                    status_code,
                    www_authenticate,
                    server_name,
                },
            ..
        } => ToolListError::UpstreamAuth(UpstreamAuthError {
            status_code,
            www_authenticate,
            server_name,
        }),
        other @ ListingError::Failed {
            carrier: ListCarrier::ServerList { .. },
            ..
        } => ToolListError::Listing(other),
    }
}

pub(super) fn install(registry: &McpRegistry, listing: &Arc<Listing>) {
    if Handle::try_current().is_ok() {
        registry.install_lister(Arc::new(Lister(Arc::downgrade(listing))));
    }
}
