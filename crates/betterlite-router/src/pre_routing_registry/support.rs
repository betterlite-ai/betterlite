use super::{Arc, DeploymentCatalog, DeploymentSpec, RouteEmbedder, Snapshot};
use crate::bandit_math::sampler::QualitySampler;
use crate::catalog_updates::entries::ModelEntry;
use crate::deployment_identity::{error::InvalidDeployment, params::litellm_params};
use crate::model_catalog_lookup::alias::from_config;
use crate::routing_value_store::StoreSettings;
use crate::semantic_router::service::CallerContext as Ctx;
use crate::strategy_registration::declarations::declarations;
use crate::strategy_registration::error::RegistrationError;
use crate::strategy_registration::{Ports, StrategyRegistration};
use arc_swap::ArcSwap;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use rand::{SeedableRng as _, rngs::StdRng};
use serde::Deserialize;
use std::{collections::BTreeMap, future::ready, io, sync::Mutex};
pub const LOCAL: StoreSettings = StoreSettings {
    max_size_in_memory: Some(128),
    default_ttl_seconds: None,
    max_size_per_item: None,
    loaded_max_size_per_item_kib: 1024,
};
type Vectors = io::Result<Vec<Vec<f64>>>;
pub struct Offline;
impl RouteEmbedder for Offline {
    type Error = io::Error;
    fn embed_documents(&self, _: &str, _: Vec<String>) -> impl Future<Output = Vectors> {
        ready(Err(io::Error::from(io::ErrorKind::Unsupported)))
    }
    fn embed_query(&self, _: &str, _: String, _: &str, _: &Ctx) -> impl Future<Output = Vectors> {
        ready(Err(io::Error::from(io::ErrorKind::Unsupported)))
    }
}
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Registration(#[from] RegistrationError),
    #[error(transparent)]
    Deployment(#[from] InvalidDeployment),
}
#[derive(Deserialize)]
struct Document {
    model_list: Vec<ModelEntry>,
}
pub fn load(text: &str) -> Result<Snapshot<Offline>, LoadError> {
    let lookup = BTreeMap::new();
    let config = ConfigLoader { lookup }.load(text)?;
    let declared = declarations(&config)?;
    let registration = StrategyRegistration {
        ports: Ports {
            embedder: Arc::new(Offline),
            classifier: None,
            capability: None,
            clock: Arc::new(|| 0.0_f64),
            sampler: || QualitySampler::Beta(Box::new(StdRng::seed_from_u64(0))),
            plugins: BTreeMap::new(),
        },
        writes: Mutex::new(()),
        published: ArcSwap::default(),
    };
    for row in &declared.markers {
        drop(registration.upsert(None, row, &declared.facts)?);
    }
    registration.finalize_adaptive(&declared.markers, &declared.facts)?;
    let mut catalog = DeploymentCatalog::default();
    let input: Document = serde_json::from_str(text).map_err(RegistrationError::from)?;
    for row in input.model_list {
        let name = row.model_name;
        let params = litellm_params(&row.litellm_params)?;
        let spec = DeploymentSpec::new(name, params, row.model_info, row.extra, String::new)?;
        catalog.push(spec);
    }
    Ok(Snapshot {
        catalog: Arc::new(catalog),
        strategies: registration.published.load_full(),
        aliases: from_config(&config.sections.deployment_catalog.model_group_alias),
        settings: config.sections.tag_routing,
    })
}
