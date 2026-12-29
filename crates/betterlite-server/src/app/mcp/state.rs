mod tests;

use betterlite_sdk::mcp_loop::{GatewayRuntime, error::McpLoopSetupError};
use betterlite_server_mcp::mcp::{
    tool_call::limits::CallLimits,
    tool_listing::alerts::CatalogAlerts,
    upstream_discovery::{Discovery, client::LiveClients},
};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use chrono::{DateTime, Utc};
use std::sync::{Arc, OnceLock, Weak};
use uuid::Uuid;

use betterlite_mcp::config_loader::ports::InstructionsCache;
use betterlite_server_mcp::mcp::startup_diagnostics::check_separator;

use crate::app::mcp::core::McpCore;
use crate::app::mcp::core::health::McpHealth;
use crate::app::mcp::identity::McpIdentity;
use crate::app::mcp::oauth_flows::McpOauth;
use crate::app::mcp::tokens::McpTokens;
use crate::app::mcp::upstream::{McpUpstream, UpstreamBuildError};
use crate::state::ServerState;

// LiteLLM's MCP module globals: one value per process that the keyed routes, the public routes and start all read
pub struct McpState {
    pub(super) server: Weak<ServerState>,
    pub(crate) now: fn() -> DateTime<Utc>,
    pub(crate) id: fn() -> Uuid,
    pub(super) chat: Result<GatewayRuntime, McpLoopSetupError>,
    pub(super) limits: Arc<CallLimits>,
    pub(super) alerts: Arc<CatalogAlerts>,
    pub(super) discovery: OnceLock<Option<Arc<Discovery<LiveClients>>>>,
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
        let instructions: Arc<dyn InstructionsCache> = Arc::<McpHealth>::clone(&core.health);
        if let Err(error) = core.registry.instructions.cache.set(instructions) {
            tracing::error!(%error, "MCP registry already has an instructions cache");
        }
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
        Self {
            server: Arc::downgrade(state),
            now: Utc::now,
            id: Uuid::new_v4,
            chat: gateway_runtime(),
            limits: Arc::default(),
            alerts: Arc::default(),
            discovery: OnceLock::new(),
            core,
            identity,
            tokens,
            oauth,
            upstream,
        }
    }
}

fn gateway_runtime() -> Result<GatewayRuntime, McpLoopSetupError> {
    CollectedCounter::bundled()
        .map(|counter| GatewayRuntime {
            counter,
            clock: || Utc::now().timestamp(),
            id: Uuid::new_v4,
        })
        .ok_or(McpLoopSetupError::Counter)
        .inspect_err(|error| tracing::error!(%error))
}
