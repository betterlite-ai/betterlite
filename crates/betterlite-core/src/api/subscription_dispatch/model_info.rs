use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_models::catalog::{BundledCatalog, CatalogError, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::full_model_metadata::error::FullMetadataError;
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::full_model_metadata::{
    HelperQuery, HelperSources, get_model_info_helper_cached,
};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::error::ModelMetadataError;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::{
    ModelCostMap, ModelCostMapError, NameNormalizers,
};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use futures_util::FutureExt as _;
use indexmap::IndexMap;

use super::SubscriptionRuntime;
use crate::api::copilot_responses::model_gate::{MergedModelInfo, supports_responses_api};
use crate::cost::completion::lookup::NoHfConfig;

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum CopilotModelInfoError {
    #[error("bundled catalog: {0}")]
    Catalog(#[from] CatalogError),
    #[error("model cost map: {0}")]
    CostMap(#[from] ModelCostMapError),
    #[error("the model info lookup did not answer without waiting")]
    Pending,
    #[error(transparent)]
    Metadata(#[from] FullMetadataError<Infallible>),
}

// _cached_get_model_info_helper over the bundled catalog, with each deployment's model_info laid over the entry its model finds
pub struct CopilotModelInfo {
    map: ModelCostMap,
    catalog: Arc<ModelCatalog>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
    hf: HfConfigClient<NoHfConfig>,
    keys: Mutex<ModelCostKeys>,
    cache: ModelInfoCache,
    overlays: BTreeMap<String, IndexMap<String, Json>>,
}

impl CopilotModelInfo {
    pub fn new(config: &Config) -> Result<Self, CopilotModelInfoError> {
        let mut bundled = BundledCatalog::default();
        let catalog = bundled.get();
        let bytes = (bundled.asset)()?;
        Ok(Self {
            map: ModelCostMap::parse(&bytes)?,
            catalog,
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
            keys: Mutex::new(ModelCostKeys::default()),
            cache: ModelInfoCache::new(
                config
                    .sections
                    .full_model_metadata
                    .default_max_lru_cache_size,
            ),
            overlays: deployment_overlays(config),
        })
    }

    fn merged(
        &self,
        query: &HelperQuery<'_>,
        overlay: Option<&IndexMap<String, Json>>,
    ) -> Result<ModelInfo, CopilotModelInfoError> {
        let resolution = ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let environment = MetadataEnvironment {
            model_cost: &self.map.entries,
            vertex: &self.map.vertex,
            generalizations: &self.catalog.generalizations,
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
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let found =
            get_model_info_helper_cached(query, &sources, &mut keys, &self.cache).now_or_never();
        drop(keys);
        let mut fields = match found {
            Some(Ok(handle)) => handle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .fields
                .clone(),
            // a deployment's registered entry makes its model mapped even when the catalog has no entry
            Some(Err(FullMetadataError::Metadata(ModelMetadataError::NotMapped { .. }))) => {
                IndexMap::new()
            }
            Some(Err(error)) => return Err(CopilotModelInfoError::Metadata(error)),
            None => return Err(CopilotModelInfoError::Pending),
        };
        if let Some(overlay) = overlay {
            for (name, value) in overlay {
                fields.insert(name.clone(), value.clone());
            }
        }
        Ok(ModelInfo { fields })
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

// the normalizer table takes a fn item, and core cannot depend on betterlite-bedrock for its region split
// ast-grep-ignore: no-one-line-functions
fn region_split(model: &str) -> (Option<&str>, &str) {
    (None, model)
}

// B1515's source over the production model info, so the gate reads the deployment's own model_info too
pub struct CopilotSource<'source> {
    info: &'source CopilotModelInfo,
    overlay: Option<&'source IndexMap<String, Json>>,
}

impl MergedModelInfo for CopilotSource<'_> {
    type Error = CopilotModelInfoError;

    fn merged_info(
        &mut self,
        query: &HelperQuery<'_>,
    ) -> impl Future<Output = Result<ModelInfo, Self::Error>> + Send {
        ready(self.info.merged(query, self.overlay))
    }
}

impl SubscriptionRuntime {
    // a runtime whose catalog failed to load answers false, as LiteLLM does when get_model_info raises
    pub async fn copilot_responses_supported(&self, model: &str) -> bool {
        let Ok(info) = &self.copilot_model_info else {
            return false;
        };
        let mut source = CopilotSource {
            info,
            overlay: info.overlays.get(model),
        };
        supports_responses_api(model, &mut source, &info.catalog).await
    }
}
