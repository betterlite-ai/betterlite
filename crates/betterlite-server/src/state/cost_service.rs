use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::cost_service::{CostService, CostServiceError, Policies};
use crate::savings::Context;
use crate::state::shared::Shared;
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::types::Config;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{BundledCatalog, CatalogError, ModelCatalog};
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use jiff::tz::TimeZoneDatabase;

#[derive(Debug, thiserror::Error)]
pub enum SlotError {
    #[error("the bundled model cost map is unavailable: {0}")]
    Bundled(#[from] CatalogError),
    #[error("the cost service could not be built: {0}")]
    Service(#[from] CostServiceError),
}

// What the cost recipe reads besides the config: Shared's fields on the server, the chat executor's catalog and client at startup.
#[derive(Clone, Copy)]
pub struct CostInputs<'run> {
    pub environment: &'run BTreeMap<String, String>,
    pub bundled_catalog: &'run Arc<ModelCatalog>,
    pub http: &'run ProxiedClient,
    pub overrides: &'run Arc<RuntimeOverrides>,
}

// The shared cost resource, built once from the bundled price map, the configured model names and the cost adjustments; the router attempt's metadata step holds the same service.
pub struct Slot {
    pub service: Result<Arc<CostService<ProviderFormulas>>, SlotError>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let snapshot = shared.model_cost.load();
        Self {
            service: build_cost_service(
                config,
                CostInputs {
                    environment: &shared.environment,
                    bundled_catalog: &snapshot.catalog,
                    http: &shared.http,
                    overrides: &shared.config_sync.runtime_overrides,
                },
                TimeZoneDatabase::from_env(),
            )
            .map(Arc::new),
        }
    }

    // No router is bound to this resource, so savings prices by the public lookup alone.
    #[must_use]
    pub fn savings(&self) -> Option<Context<'_>> {
        let Ok(service) = &self.service else {
            return None;
        };
        Some(Context {
            lookup: &service.lookup,
            deployments: None,
        })
    }
}

pub fn build_cost_service(
    config: &Config,
    inputs: CostInputs<'_>,
    database: TimeZoneDatabase,
) -> Result<CostService<ProviderFormulas>, SlotError> {
    let bytes = (BundledCatalog::default().asset)()?;
    let known_model_names: BTreeSet<String> = config
        .model_list
        .iter()
        .map(|deployment| deployment.model_name.clone())
        .collect();
    let settings = LookupSettings {
        known_model_names,
        custom_providers: BTreeSet::new(),
        environment: inputs.environment.clone(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    };
    let metadata = &config.sections.full_model_metadata;
    let cache = ModelInfoCache::new(metadata.default_max_lru_cache_size);
    let lookup = CatalogLookup::new(&bytes, Arc::clone(inputs.bundled_catalog), settings)
        .map_err(CostServiceError::Lookup)?;
    let hf = HfConfigClient {
        client: inputs.http.clone(),
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    };
    Ok(CostService::new(
        lookup,
        &config.sections.cost_adjustments,
        Policies::native(),
        database,
        Arc::clone(inputs.overrides),
    )?
    .with_model_info(hf, cache, metadata.together))
}
