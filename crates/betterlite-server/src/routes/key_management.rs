use std::sync::Arc;

use axum::Router;
use axum::routing::post;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use tokio::sync::RwLock;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod cache;
mod effects;
mod errors;
mod generation;
mod handlers;

const GENERATE_PATH: &str = "/key/generate";
const SERVICE_ACCOUNT_GENERATE_PATH: &str = "/key/service-account/generate";

// Everything the two generate routes read besides the request: the writer pool, the stored-secret cipher and the MCP registry.
pub(super) struct KeyManagementState {
    pub(super) server: Arc<ServerState>,
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) cipher: StoredCipher<OsNonces, TracingDiagnostics>,
    pub(super) registry: SharedRegistry,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let mounted = Arc::new(KeyManagementState {
        server: Arc::clone(state),
        database: cli_writer_store(state),
        cipher: StoredCipher {
            settings: state.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
        registry: Arc::new(RwLock::new(ServerRegistry::new(
            RegistrySettings {
                public_mcp_servers: Vec::new(),
                public_hub_strict: false,
                internal_ip_ranges: None,
            },
            Vec::new(),
            Vec::new(),
        ))),
    });
    Router::new()
        .route(GENERATE_PATH, post(handlers::generate))
        .route(SERVICE_ACCOUNT_GENERATE_PATH, post(handlers::generate))
        .with_state(mounted)
}
