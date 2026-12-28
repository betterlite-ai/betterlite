mod access;
pub mod listing;
pub mod search;
mod tests;
mod tokens;
use super::McpState;
use crate::app::mcp::{identity::access::LiveAccessibleSources, upstream::McpUpstream};
use crate::state::ServerState;
use std::sync::Arc;

struct Ports {
    state: Arc<ServerState>,
    mcp: Arc<McpState>,
    upstream: Arc<McpUpstream>,
    sources: Arc<LiveAccessibleSources>,
}
