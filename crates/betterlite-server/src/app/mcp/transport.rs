pub(crate) mod admission;
mod challenge;
pub(super) mod instructions;
mod lookups;
pub mod ports;
pub(crate) mod responses;
pub(super) mod scope;
mod tests;

use self::ports::ProdPorts;
use super::{rest::tools::Ports, state::McpState};
use crate::state::ServerState;
use axum::Router;
use betterlite_server_mcp::mcp::transport_handler::{McpTransport, routes::mcp_app_routes};
use betterlite_server_mcp::mcp_path_routes::{self, McpPathRoutesState};
use std::sync::{Arc, Mutex, PoisonError};

// Erase the weak reference's type to break the ServerState and MCP transport auto-trait recursion.
pub(super) type BackendLookup = dyn Fn() -> Option<Arc<Ports>> + Send + Sync;
#[derive(Default)]
pub struct BackendSlot(pub(super) Mutex<Option<Arc<BackendLookup>>>);

pub(super) fn build_transport(
    state: &ServerState,
) -> (Arc<McpTransport<ProdPorts>>, Arc<BackendSlot>) {
    let backend = Arc::default();
    let ports = ProdPorts::new(state, Arc::clone(&backend));
    (Arc::new(McpTransport::new(ports)), backend)
}

impl Ports {
    pub(in crate::app::mcp) fn share(self) -> Arc<Self> {
        let slot = Arc::clone(&self.mcp.backend);
        let mut current = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ports) = current.as_ref().and_then(|lookup| lookup()) {
            return ports;
        }
        let ports = Arc::new(self);
        let weak = Arc::downgrade(&ports);
        *current = Some(Arc::new(move || weak.upgrade()));
        ports
    }
}

fn mounted_backend(slot: &BackendSlot) -> Option<Arc<Ports>> {
    slot.0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|lookup| lookup())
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
