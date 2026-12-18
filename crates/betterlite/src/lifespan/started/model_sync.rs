use std::sync::Arc;

use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_models::reload::CatalogService;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;

use crate::deployment_sync::config_params::CachedConfigParams;

// the reload sources and cached config params startup makes once after the database opens
pub struct ModelSync {
    pub reload_sources: ReloadSources,
    pub cost_map: Arc<CatalogService>,
    pub beta_headers: Arc<BetaConfigLoader>,
    pub config_params: Arc<CachedConfigParams>,
}
