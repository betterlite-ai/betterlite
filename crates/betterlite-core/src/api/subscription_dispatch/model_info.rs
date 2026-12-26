use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::full_model_metadata::error::FullMetadataError;
use betterlite_models::full_model_metadata::record::{ModelInfo, ModelInfoHandle};
use betterlite_models::full_model_metadata::{
    HelperQuery, HelperSources, get_model_info_helper_cached,
};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::error::ModelMetadataError;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::NameNormalizers;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use futures_util::FutureExt as _;
use indexmap::IndexMap;

use crate::api::copilot_responses::model_gate::MergedModelInfo;
use crate::cost::completion::lookup::NoHfConfig;

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum CopilotModelInfoError {
    #[error("the model info lookup did not answer without waiting")]
    Pending,
    #[error(transparent)]
    Metadata(#[from] FullMetadataError<Infallible>),
}

// _cached_get_model_info_helper over the live cost map, with each deployment's model_info laid over the entry its model finds
pub struct CopilotModelInfo {
    // the one live cost map; the responses gate loads it once per call
    pub(super) model_cost: Arc<CatalogStore>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
    hf: HfConfigClient<NoHfConfig>,
    // LiteLLM's swap clears the model info caches, so each new map starts with empty keys and entries
    lookups: CatalogDerived<LookupCaches>,
    cache_size: i64,
    pub(super) overlays: BTreeMap<String, IndexMap<String, Json>>,
}

// the cost map keys and the helper's cached entries for one snapshot
struct LookupCaches {
    keys: Mutex<ModelCostKeys>,
    cache: ModelInfoCache,
}

impl CopilotModelInfo {
    #[must_use]
    pub fn new(config: &Config, model_cost: Arc<CatalogStore>) -> Self {
        Self {
            model_cost,
            known_model_names: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
            registry: JSONProviderRegistry::load(),
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            lookups: CatalogDerived::default(),
            cache_size: config
                .sections
                .full_model_metadata
                .default_max_lru_cache_size,
            overlays: deployment_overlays(config),
        }
    }

    fn merged(
        &self,
        query: &HelperQuery<'_>,
        deployment: Option<&IndexMap<String, Json>>,
        snapshot: &Arc<CatalogSnapshot>,
    ) -> Result<ModelInfo, CopilotModelInfoError> {
        let mut fields = fields_of(self.cached_fields(query, snapshot))?;
        if let Some(overlay) = deployment {
            for (name, value) in overlay {
                fields.insert(name.clone(), value.clone());
            }
        }
        Ok(ModelInfo { fields })
    }

    fn cached_fields(
        &self,
        query: &HelperQuery<'_>,
        snapshot: &Arc<CatalogSnapshot>,
    ) -> Option<Result<ModelInfoHandle, FullMetadataError<Infallible>>> {
        let resolution = ResolutionContext {
            catalog: &snapshot.catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let environment = MetadataEnvironment {
            model_cost: &snapshot.cost_map.entries,
            vertex: &snapshot.cost_map.vertex,
            generalizations: &snapshot.catalog.generalizations,
            resolution: &resolution,
            normalizers: NameNormalizers {
                bedrock_base_model: get_bedrock_base_model,
                bedrock_routing_prefix: strip_bedrock_routing_prefix,
                mantle_region_split: region_split,
            },
        };
        let sources = HelperSources {
            environment: &environment,
            dynamic: &NoDynamicMetadata,
            hf: &self.hf,
        };
        let lookups = self.lookups.get(snapshot, |_, _| LookupCaches {
            keys: Mutex::new(ModelCostKeys::default()),
            cache: ModelInfoCache::new(self.cache_size),
        });
        let mut keys = lookups.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let found =
            get_model_info_helper_cached(query, &sources, &mut keys, &lookups.cache).now_or_never();
        drop(keys);
        found
    }
}

fn fields_of(
    found: Option<Result<ModelInfoHandle, FullMetadataError<Infallible>>>,
) -> Result<IndexMap<String, Json>, CopilotModelInfoError> {
    match found {
        Some(Ok(handle)) => Ok(handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fields
            .clone()),
        // a deployment's registered entry makes its model mapped even when the catalog has no entry
        Some(Err(FullMetadataError::Metadata(ModelMetadataError::NotMapped { .. }))) => {
            Ok(IndexMap::new())
        }
        Some(Err(error)) => Err(CopilotModelInfoError::Metadata(error)),
        None => Err(CopilotModelInfoError::Pending),
    }
}

// the router registers a deployment's model_info under its litellm model, and a later entry overwrites the earlier one
fn deployment_overlays(config: &Config) -> BTreeMap<String, IndexMap<String, Json>> {
    let mut overlays = BTreeMap::new();
    for deployment in &config.model_list {
        let Some(model) = &deployment.litellm_params.model else {
            continue;
        };
        let mut fields = IndexMap::new();
        if let Some(id) = &deployment.model_info.id {
            fields.insert(String::from("id"), Json::Text(id.clone()));
        }
        if !deployment.model_info.access_groups.is_empty() {
            let groups = deployment
                .model_info
                .access_groups
                .iter()
                .cloned()
                .map(Json::Text)
                .collect();
            fields.insert(String::from("access_groups"), Json::List(groups));
        }
        overlays.insert(model.clone(), fields);
    }
    overlays
}

// ast-grep-ignore: no-one-line-functions
const fn region_split(model: &str) -> (Option<&str>, &str) {
    (None, model)
}

// B1515's source over the production model info, so the gate reads the deployment's own model_info too
pub struct CopilotSource<'source> {
    pub(super) info: &'source CopilotModelInfo,
    pub(super) overlay: Option<&'source IndexMap<String, Json>>,
    // the snapshot the gate loaded, so the entry and the endpoint check read one map
    pub(super) snapshot: &'source Arc<CatalogSnapshot>,
}

impl MergedModelInfo for CopilotSource<'_> {
    type Error = CopilotModelInfoError;

    fn merged_info(
        &mut self,
        query: &HelperQuery<'_>,
    ) -> impl Future<Output = Result<ModelInfo, Self::Error>> + Send {
        ready(self.info.merged(query, self.overlay, self.snapshot))
    }
}
