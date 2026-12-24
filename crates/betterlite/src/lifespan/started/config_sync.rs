use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPort;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::server_registries::PassThroughState;
use tokio::sync::Mutex as AsyncMutex;

use crate::db_config_overlay::route_installer::RouteInstaller;
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::DbObjectSync;

// LiteLLM keeps the pass-through router, ProxyConfig and the object loaders as module globals, so each exists once here
pub struct ConfigSync {
    pub pass_through: Arc<PassThroughState>,
    pub overlay: Arc<AsyncMutex<OverlayState>>,
    pub config_overlay: Arc<dyn ConfigOverlayPort>,
    pub runtime_overrides: Arc<RuntimeOverrides>,
    pub route_installer: Arc<RouteInstaller>,
    pub object_sync: Arc<DbObjectSync>,
    // the overlay's live config, taken once from its state so the server's settings store reads the same lock
    pub live_config: Arc<AsyncMutex<ProxyConfigState>>,
    pub cipher: Arc<DbCipher>,
    pub config_cache: Arc<DualCache<LocalMemoryOps>>,
    pub config_ttl_seconds: f64,
}
