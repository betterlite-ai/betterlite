use super::Ports;
use crate::app::mcp::upstream::listing::Listing;
use async_trait::async_trait;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::{
    registry_reload::ports::ToolListError,
    request_context::McpContext,
    server_record::MCPServer,
    server_utils::prefixes::{iter_known_server_prefixes, match_known_server_prefix},
};
use betterlite_server_mcp::mcp::tool_listing::ListingRequest;
use betterlite_server_mcp::mcp::{
    ops_auth::{HeaderInput, ServerAuth, prepare_headers},
    ops_execution::warm_up::ToolWarmUp,
    upstream_client::Caller,
};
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
            let live = registry.servers.read().await;
            live.get_registry().into_iter().cloned().collect()
        };
        for server in servers {
            let deferred = registry.slots.slot_exists(&server.fields.server_id);
            if deferred || server.needs_user_oauth_token() {
                continue;
            }
            match lister.list_tools(&server).await {
                Ok(tools) => record(registry, &server, tools.into_iter().map(|tool| tool.name)),
                Err(error) => tracing::warn!(%error, server = %server.fields.name, "MCP startup listing failed"),
            }
        }
        lister
    }).await;
}
fn record(registry: &McpRegistry, server: &MCPServer, tools: impl Iterator<Item = String>) {
    let known = iter_known_server_prefixes(server, &registry.prefixes);
    let mut owners = registry
        .owners
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    for tool_name in tools {
        let name = &server.fields.name;
        if let Some((_, bare)) = match_known_server_prefix(&tool_name, &known, &registry.prefixes) {
            owners.mapping.insert(bare, name.clone());
        }
        owners.mapping.insert(tool_name, name.clone());
    }
}

#[async_trait]
impl ToolWarmUp for &Ports {
    async fn list_before_call(
        &self,
        server: &MCPServer,
        _tool_name: &str,
        _allowed: &[MCPServer],
        headers: &HeaderInput<'_>,
    ) {
        let mut context = McpContext::default();
        let prepared = match prepare_headers(server, headers, &mut context) {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(%error,"MCP warm-up headers unavailable");
                return;
            }
        };
        let auth = prepared.auth.map(|value| match value {
            ServerAuth::Headers(map) => AuthValue::Headers(map),
            ServerAuth::Token(token) => AuthValue::Text(token),
        });
        let input = ListingRequest {
            mcp_auth_header: auth.as_ref(),
            extra_headers: prepared.extra.unwrap_or_default(),
            caller: Caller {
                auth: headers.auth,
                raw_headers: headers.raw,
                client_ip: None,
                root_path: "",
            },
            oauth2_headers: headers.oauth,
            ..ListingRequest::default()
        };
        let listing = &self.upstream.listing;
        let registry = &self.mcp.core.registry;
        match listing.server_tools(server, &input, &mut context).await {
            Ok(tools) => record(registry, server, tools.into_iter().map(|tool| tool.name)),
            Err(error) => tracing::warn!(%error, "MCP first-call listing failed"),
        }
    }
}
