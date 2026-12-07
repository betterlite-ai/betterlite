use std::future::Future;
use std::sync::PoisonError;

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::full_model_metadata::{
    HelperQuery, HelperSources, get_model_info_helper_cached,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup};
use betterlite_models::resolution::ResolutionContext;

// litellm.get_model_info for the deployments being built, over the bundled cost map a request would read.
pub(super) struct RouterModelInfo<'call, 'resolution> {
    pub(super) cost_map: &'call ModelCostMap,
    pub(super) resolution: &'call ResolutionContext<'resolution>,
    pub(super) hf: &'call HfConfigClient<NoHfConfig>,
    pub(super) cache: &'call ModelInfoCache,
}

impl ModelInfoLookup for RouterModelInfo<'_, '_> {
    fn get_model_info(
        &self,
        model: &str,
        _model_cost: &JsonObject,
        keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        async move {
            let environment = MetadataEnvironment {
                model_cost: &self.cost_map.entries,
                vertex: &self.cost_map.vertex,
                generalizations: &self.resolution.catalog.generalizations,
                resolution: self.resolution,
                normalizers: name_normalizers(),
            };
            let sources = HelperSources {
                environment: &environment,
                dynamic: &NoDynamicMetadata,
                hf: self.hf,
            };
            let query = HelperQuery {
                model,
                custom_llm_provider: None,
                api_base: None,
            };
            get_model_info_helper_cached(&query, &sources, keys, self.cache)
                .await
                .ok()
                .map(|handle| {
                    handle
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .fields
                        .clone()
                })
        }
    }

    // nothing on this router calls it yet; B10260 reads the cache this clears
    #[cfg_attr(test, mutants::skip)]
    fn clear_caches(&self) {
        self.cache.cache_clear();
    }
}
