mod tests;

use std::sync::Arc;

use betterlite_mcp::byok_consent::store::AuthCodeStore;
use betterlite_server_mcp::mcp::startup_diagnostics::check_separator;

use crate::app::mcp::core::McpCore;
use crate::app::mcp::identity::McpIdentity;
use crate::app::mcp::tokens::McpTokens;
use crate::state::ServerState;

// LiteLLM's MCP module globals: one value per process that the keyed routes, the public routes and start all read
pub struct McpState {
    pub core: McpCore,
    pub identity: McpIdentity,
    pub tokens: McpTokens,
    // _byok_auth_codes: the consent page writes the codes the token route redeems
    pub byok_codes: Arc<AuthCodeStore>,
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
        let identity = McpIdentity::build(&core, state);
        let tokens = McpTokens::build(&core, &identity, &state.shared);
        Self {
            core,
            identity,
            tokens,
            byok_codes: Arc::new(AuthCodeStore::new()),
        }
    }
}
