use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::cost_service::{CostService, CostServiceError, Policies};
use crate::savings::Context;
use crate::state::shared::Shared;
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::types::Config;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings};
use betterlite_models::catalog::{BundledCatalog, CatalogError};
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use jiff::tz::TimeZoneDatabase;

#[derive(Debug, thiserror::Error)]
pub enum SlotError {
    #[error("the bundled model cost map is unavailable: {0}")]
    Bundled(#[from] CatalogError),
    #[error("the cost service could not be built: {0}")]
    Service(#[from] CostServiceError),
}

// The shared cost resource, built once from the bundled price map, the configured model names and the cost adjustments.
pub struct Slot {
    pub service: Result<CostService<ProviderFormulas>, SlotError>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            service: build(config, shared, TimeZoneDatabase::from_env()),
        }
    }

    // No router is bound to this resource, so savings prices by the public lookup alone.
    #[must_use]
    pub const fn savings(&self) -> Option<Context<'_>> {
        let Ok(service) = &self.service else {
            return None;
        };
        Some(Context {
            lookup: &service.lookup,
            deployments: None,
        })
    }
}

fn build(
    config: &Config,
    shared: &Shared,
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
        environment: BTreeMap::new(),
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    };
    let cache = ModelInfoCache::new(
        config
            .sections
            .full_model_metadata
            .default_max_lru_cache_size,
    );
    let lookup = CatalogLookup::new(&bytes, Arc::clone(&shared.bundled_catalog), settings)
        .map_err(CostServiceError::Lookup)?
        .with_cache(cache);
    let hf = HfConfigClient {
        client: shared.http.clone(),
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    };
    Ok(CostService::build(
        lookup,
        &config.sections.cost_adjustments,
        Policies::native(),
        database,
        Some(hf),
    )?)
}
