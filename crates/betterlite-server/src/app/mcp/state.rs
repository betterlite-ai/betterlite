mod tests;

use std::sync::Arc;

use betterlite_server_mcp::mcp::startup_diagnostics::check_separator;

use super::transport::instructions::Instructions;
use super::transport::{BackendSlot, build_transport, ports::ProdPorts};
use crate::app::mcp::core::McpCore;
use crate::app::mcp::identity::McpIdentity;
use crate::app::mcp::oauth_flows::McpOauth;
use crate::app::mcp::tokens::McpTokens;
use crate::app::mcp::upstream::{McpUpstream, UpstreamBuildError};
use crate::state::ServerState;
use betterlite_server_mcp::mcp::transport_handler::McpTransport;

// LiteLLM's MCP module globals: one value per process that the keyed routes, the public routes and start all read
pub struct McpState {
    pub transport: Arc<McpTransport<ProdPorts>>,
    pub(super) backend: BackendSlot,
    pub(super) instructions: Arc<Instructions>,
    pub core: McpCore,
    pub identity: McpIdentity,
    pub tokens: McpTokens,
    pub oauth: McpOauth,
    pub upstream: Result<Arc<McpUpstream>, Arc<UpstreamBuildError>>,
}

impl McpState {
    // a second build would split the per-user caches between the keyed and the public routes
    #[must_use]
    pub fn shared(state: &Arc<ServerState>) -> Arc<Self> {
        let held = state
            .shared
            .mcp_area
            .get_or_init(|| Arc::new(Self::build(state)));
        Arc::clone(held)
    }

    fn build(state: &Arc<ServerState>) -> Self {
        let core = McpCore::build(&state.config, &state.shared);
        // LiteLLM probes the separator at import time, so an invalid one warns once per process
        check_separator(&core.settings.prefix_separator);
        let identity = McpIdentity::build(&core, &state.config, &state.shared);
        identity.gateway.bind(state);
        let tokens = McpTokens::build(&core, &identity, &state.shared);
        let oauth = McpOauth::build(&core, &identity, &tokens, &state.config, &state.shared);
        if oauth.route_auth.state.set(Arc::downgrade(state)).is_err() {
            tracing::error!("MCP OAuth authentication already bound");
        }
        let upstream = McpUpstream::build(&core, &tokens, state)
            .map(Arc::new)
            .map_err(Arc::new);
        let (transport, backend) = build_transport(state);
        Self {
            transport,
            instructions: Instructions::bind(&core, upstream.as_ref().ok()),
            backend,
            core,
            identity,
            tokens,
            oauth,
            upstream,
        }
    }
}
