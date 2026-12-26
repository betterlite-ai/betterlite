use std::sync::Arc;

use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_models::reload::CatalogService;
use betterlite_server_base::route_read_through::ModelReadThrough;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::reload_routes::ports::CatalogReload;

use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::config_params::CachedConfigParams;
use crate::job_scheduler::JobFn;
use crate::lifespan::startup::model_sync::leases::SpendLeases;
use crate::lifespan::sync_wiring::deployment::JobSettings;

pub struct ModelSync {
    pub reload_sources: ReloadSources,
    pub cost_map: Arc<CatalogService>,
    pub beta_headers: Arc<BetaConfigLoader>,
    // the timer's cost map source, handed to the reload routes
    pub catalog_reload: Arc<dyn CatalogReload>,
    pub config_params: Arc<CachedConfigParams>,
    pub spend_leases: Arc<SpendLeases>,
    // LiteLLM's one ProxyConfig, which is also the auto-router catalog the route preview reads
    pub deployment_sync: Arc<DeploymentSync>,
    pub sync_port: Arc<dyn DeploymentSyncPort>,
    // None without a database, as _attempt_db_model_read_through answers false without prisma_client
    pub model_read_through: Option<Arc<dyn ModelReadThrough>>,
    pub cleanup_job: JobFn,
    pub job_settings: JobSettings,
}
