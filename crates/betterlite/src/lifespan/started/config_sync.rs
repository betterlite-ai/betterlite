use std::sync::Arc;

use betterlite_server_ops::config_overlay_port::ConfigOverlayPort;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::reload_routes::ports::ReloadConfigStore;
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
    // the timer's LiteLLM_Config rows for the reload routes; None without a database, as prisma_client None
    pub reload_config: Option<Arc<dyn ReloadConfigStore>>,
}
