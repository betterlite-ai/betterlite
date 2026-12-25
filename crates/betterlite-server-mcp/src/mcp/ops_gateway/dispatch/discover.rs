use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::wire_compat::capabilities::discovery::{
    DiscoveryRequest, ListChangedCapability, ResourcesCapability, ServerCapabilities,
    build_discovery,
};
use betterlite_mcp::wire_compat::capabilities::versions::{
    GATEWAY_OPERATIONS, HANDSHAKE_VERSIONS, LATEST_HANDSHAKE_VERSION, SpecVersion,
};

use super::GatewayOperations;
use super::details::discover;
use super::listings::list_tools_result;
use crate::mcp::ops_gateway::backend::GatewayBackend;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::results::GatewayResult;
use crate::mcp::ops_listing::backend::DiscoveryKind;

// Proxy mode advertises only the tools it answers itself; every other listing feeds the capabilities
pub(super) async fn discovery_capabilities<Backend>(
    operations: &GatewayOperations<Backend>,
    context: &OperationContext,
) -> Result<ServerCapabilities, GatewayError>
where
    Backend: GatewayBackend,
{
    if context.mcp_proxy_mode {
        let tools = list_tools_result(operations, context, false).await?;
        return Ok(ServerCapabilities {
            tools: (!tools.tools.is_empty()).then_some(ListChangedCapability::default()),
            prompts: None,
            resources: None,
            extensions: None,
        });
    }
    let (tools, prompts, resources, templates) = tokio::join!(
        list_tools_result(operations, context, false),
        discover(operations, DiscoveryKind::Prompts, context),
        discover(operations, DiscoveryKind::Resources, context),
        discover(operations, DiscoveryKind::Templates, context),
    );
    let listed = tools?;
    let has_resources = !resources.resources.is_empty() || !templates.templates.is_empty();
    Ok(ServerCapabilities {
        tools: (!listed.tools.is_empty()).then_some(ListChangedCapability::default()),
        prompts: (!prompts.prompts.is_empty()).then_some(ListChangedCapability::default()),
        resources: has_resources.then_some(ResourcesCapability::default()),
        extensions: None,
    })
}

pub(super) fn discovery_result(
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
    context.protocol_version.as_deref().map_or_else(
        || SpecVersion::from_wire(LATEST_HANDSHAKE_VERSION),
        SpecVersion::from_wire,
    )
}
