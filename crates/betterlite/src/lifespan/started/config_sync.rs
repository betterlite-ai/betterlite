use std::sync::Arc;

use betterlite_server::state::shared::SharedConfigSync;
use betterlite_server_ops::reload_routes::ports::ReloadConfigStore;
use tokio::sync::Mutex as AsyncMutex;

use crate::background_jobs::bodies::ports::ReloadRowsPort;
use crate::db_config_overlay::route_installer::RouteInstaller;
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::DbObjectSync;

// LiteLLM keeps the pass-through router, ProxyConfig and the object loaders as module globals, so each exists once here
pub struct ConfigSync {
    pub overlay: Arc<AsyncMutex<OverlayState>>,
    pub route_installer: Arc<RouteInstaller>,
    pub object_sync: Arc<DbObjectSync>,
    // the group the server reads, built once so StartupOutputs hands over these same Arcs
    pub shared: SharedConfigSync,
    // the timer's LiteLLM_Config rows for the reload routes; None without a database, as prisma_client None
    pub(crate) reload_rows: Option<Arc<dyn ReloadRowsPort>>,
    pub reload_config: Option<Arc<dyn ReloadConfigStore>>,
}
