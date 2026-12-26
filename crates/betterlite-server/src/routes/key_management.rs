use std::sync::Arc;

use axum::Router;
use axum::routing::post;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use tokio::sync::{OnceCell, RwLock};

use crate::routes::key_update::hooks::{LoadedHooks, load_hooks};
use crate::state::ServerState;
use crate::state::shared::routed_stores;

mod cache;
mod effects;
mod errors;
mod generation;
mod handlers;
pub(crate) mod openapi;
mod tests;

const GENERATE_PATH: &str = "/key/generate";
const SERVICE_ACCOUNT_GENERATE_PATH: &str = "/key/service-account/generate";

// Everything the two generate routes read besides the request: the writer pool, the stored-secret cipher and the MCP registry.
pub(super) struct KeyManagementState {
    pub(super) server: Arc<ServerState>,
    pub(super) database: Option<RoutedStores>,
    pub(super) cipher: StoredCipher<OsNonces, TracingDiagnostics>,
    pub(super) registry: SharedRegistry,
    hooks: OnceCell<Arc<LoadedHooks>>,
}

impl KeyManagementState {
    pub(super) async fn loaded_hooks(&self) -> Arc<LoadedHooks> {
        Arc::clone(
            self.hooks
                .get_or_init(|| async {
                    Arc::new(
                        load_hooks(
                            self.server.as_ref(),
                            self.server.shared.python_hooks.as_ref(),
                        )
                        .await,
                    )
                })
                .await,
        )
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let mounted = Arc::new(KeyManagementState {
        server: Arc::clone(state),
        database: routed_stores(state),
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
        hooks: OnceCell::new(),
    });
    Router::new()
        .route(GENERATE_PATH, post(handlers::generate))
        .route(SERVICE_ACCOUNT_GENERATE_PATH, post(handlers::generate))
        .with_state(mounted)
}
