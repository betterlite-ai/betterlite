use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_core::model_catalog_fetch::{HttpFetch, TokioSleep};
use betterlite_db::gateway_request_tracking::SystemClock;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::reload::{CatalogService, FetchLimits};
use betterlite_provider::anthropic_dispatch::gateway::runtime::beta_config;
use betterlite_server_ops::periodic_reloads::sources::{
    CatalogJitter, CatalogServiceSource, CatalogSourceError, HttpCatalogSource, ReloadSources,
};
use betterlite_server_ops::reload_routes::ports::CatalogReload;

#[derive(Clone, Copy)]
pub struct ReloadSourceInputs<'inputs> {
    pub config: &'inputs Config,
    pub client: &'inputs ProxiedClient,
    // the service start seeded and the fetch it seeded through, so the periodic check swaps the store the requests read
    pub cost_map: &'inputs Arc<CatalogService>,
    pub fetch: &'inputs Arc<HttpFetch>,
}

pub struct ReloadBuild {
    pub sources: ReloadSources,
    pub cost_map: Arc<CatalogService>,
    pub beta_headers: Arc<BetaConfigLoader>,
    // the timer's own cost map source, which the reload routes read and refetch
    pub catalog_reload: Arc<dyn CatalogReload>,
}

pub fn reload_sources(inputs: ReloadSourceInputs<'_>) -> Result<ReloadBuild, CatalogSourceError> {
    let cost_map = Arc::clone(inputs.cost_map);
    let beta_headers = Arc::new(beta_config(inputs.config, inputs.client));
    let cost_map_source = Arc::new(CatalogServiceSource {
        service: Arc::clone(&cost_map),
        limits: FetchLimits::default(),
        client: Arc::clone(inputs.fetch),
        sleeper: Arc::new(TokioSleep),
        jitter: CatalogJitter::try_new()?,
    });
    let sources = ReloadSources {
        clock: Arc::new(SystemClock),
        cost_map: Arc::<HttpCatalogSource>::clone(&cost_map_source),
        beta_headers: Arc::<BetaConfigLoader>::clone(&beta_headers),
    };
    Ok(ReloadBuild {
        sources,
        cost_map,
        beta_headers,
        catalog_reload: cost_map_source,
    })
}

mod tests;
