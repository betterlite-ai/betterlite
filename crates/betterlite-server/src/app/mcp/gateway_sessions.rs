mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_server_mcp::mcp::session_registry::SessionRegistry;
use betterlite_server_mcp::mcp_toolsets_and_sessions::{SessionState, session_routes};

use super::state::McpState;
use super::toolsets::span_hooks::span_effects;
use crate::state::ServerState;

// Both ports are the registry the mounted /mcp transport fills; a second one would never see its sessions
pub(super) fn routes(state: &Arc<ServerState>) -> Router {
    let registry = McpState::shared(state).transport.registry();
    session_routes(SessionState {
        report: Arc::<SessionRegistry>::clone(&registry),
        terminate: registry,
        span: span_effects(state),
    })
}
