use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::wire_compat::capabilities::discovery::{
    DiscoveryRequest, ListChangedCapability, ResourcesCapability, ServerCapabilities,
    build_discovery,
};
use betterlite_mcp::wire_compat::capabilities::versions::{
    GATEWAY_OPERATIONS, HANDSHAKE_VERSIONS, LATEST_HANDSHAKE_VERSION, SpecVersion,
};

use super::GatewayOperations;
use crate::mcp::ops_gateway::backend::GatewayBackend;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::results::GatewayResult;
use crate::mcp::ops_listing::backend::DiscoveryKind;

impl<Backend: GatewayBackend> GatewayOperations<Backend> {
    // GatewayOperations.execute's DiscoverRequest arm: the listings run together, then build_discovery
    pub(super) async fn discover_operation(
        &self,
        context: &OperationContext,
    ) -> Result<GatewayResult, GatewayError> {
        let capabilities = self.discovery_capabilities(context).await?;
        Ok(discovery_result(&self.configured, context, capabilities))
    }

    // Proxy mode advertises only the tools it answers itself; every other listing feeds the capabilities
    async fn discovery_capabilities(
        &self,
        context: &OperationContext,
    ) -> Result<ServerCapabilities, GatewayError> {
        if context.mcp_proxy_mode {
            let tools = self.list_tools_result(context, false).await?;
            return Ok(ServerCapabilities {
                tools: (!tools.tools.is_empty()).then_some(ListChangedCapability::default()),
                prompts: None,
                resources: None,
                extensions: None,
            });
        }
        let (tools, prompts, resources, templates) = tokio::join!(
            self.list_tools_result(context, false),
            self.discover(DiscoveryKind::Prompts, context),
            self.discover(DiscoveryKind::Resources, context),
            self.discover(DiscoveryKind::Templates, context),
        );
        let tools = tools?;
        let resources = !resources.resources.is_empty() || !templates.templates.is_empty();
        Ok(ServerCapabilities {
            tools: (!tools.tools.is_empty()).then_some(ListChangedCapability::default()),
            prompts: (!prompts.prompts.is_empty()).then_some(ListChangedCapability::default()),
            resources: resources.then_some(ResourcesCapability::default()),
            extensions: None,
        })
    }
}

fn discovery_result(
    configured: &[SpecVersion],
    context: &OperationContext,
    capabilities: ServerCapabilities,
) -> GatewayResult {
    GatewayResult::Discover(build_discovery(DiscoveryRequest {
        configured,
        revision: requested_revision(context),
        transport: MCPTransport::Http,
        authorized_operations: &GATEWAY_OPERATIONS,
        upstream_versions: &HANDSHAKE_VERSIONS,
        capabilities,
        client_extensions: &[],
        upstream_extensions: &[],
        instructions: None,
    }))
}

// prepare_context's protocol_version: absent takes the latest handshake revision, an explicit value is used as given
fn requested_revision(context: &OperationContext) -> Option<SpecVersion> {
    match context.protocol_version.as_deref() {
        None => SpecVersion::from_wire(LATEST_HANDSHAKE_VERSION),
        Some(version) => SpecVersion::from_wire(version),
    }
}
