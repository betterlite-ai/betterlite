pub(crate) mod admission;
mod challenge;
pub(super) mod instructions;
mod lookups;
pub mod ports;
pub(crate) mod responses;
mod tests;

use self::ports::ProdPorts;
use super::{rest::tools::Ports, state::McpState};
use crate::state::ServerState;
use axum::Router;
use betterlite_server_mcp::mcp::transport_handler::{McpTransport, routes::mcp_app_routes};
use betterlite_server_mcp::mcp_path_routes::{self, McpPathRoutesState};
use std::sync::{Arc, Mutex, PoisonError, Weak};

// Both routers own the backend. A session must not keep its own registry and ServerState alive.
pub(super) type BackendSlot = Arc<Mutex<Weak<Ports>>>;

pub(super) fn build_transport(state: &ServerState) -> (Arc<McpTransport<ProdPorts>>, BackendSlot) {
    let backend = BackendSlot::default();
    let ports = ProdPorts::new(state, Arc::clone(&backend));
    (Arc::new(McpTransport::new(ports)), backend)
}

fn mounted_backend(slot: &BackendSlot) -> Option<Arc<Ports>> {
    slot.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

pub(super) fn routes(state: &Arc<ServerState>) -> Router {
    let mcp = McpState::shared(state);
    let ports = mounted_backend(&mcp.backend).or_else(|| {
        let upstream = mcp.upstream.as_ref().ok()?;
        Ports::build(&mcp, state, upstream).map(Ports::share)
    });
    let Some(lookups) = ports else {
        tracing::error!("MCP transport initialization failed");
        return Router::new();
    };
    let transport = Arc::clone(&mcp.transport);
    mcp_path_routes::routes(McpPathRoutesState {
        handler: Arc::<McpTransport<ProdPorts>>::clone(&transport),
        lookups,
    })
    .merge(mcp_app_routes(transport))
}
