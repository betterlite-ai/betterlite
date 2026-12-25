use std::convert::Infallible;
use std::sync::{Arc, MutexGuard, PoisonError};

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::entry::ModelFields;
use betterlite_models::fireworks_catalog_metadata::{
    Catalog as FireworksCatalog, MODEL_COST_KEY_PREFIX,
};
use betterlite_models::full_model_metadata::cache::{MetadataCaches, ModelInfoCache};
use betterlite_models::full_model_metadata::record::ModelInfoHandle;
use betterlite_models::full_model_metadata::{FullMetadataSources, HelperSources, get_model_info};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_metadata_resolution::{MetadataEnvironment, MetadataRequest};
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::provider_metadata_factory::selection::MetadataQuery;
use betterlite_models::resolution::ResolutionContext;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::metadata::{ModelMetadataSource, RouterMetadata};
use futures_util::FutureExt as _;

use super::router::ProxyRouter;

mod tests;

// litellm.get_model_info for the deployments being built, over the bundled cost map a request would read.
pub(super) struct RouterModelInfo<'call, 'resolution> {
    pub(super) cost_map: &'call ModelCostMap,
    pub(super) resolution: &'call ResolutionContext<'resolution>,
    pub(super) hf: &'call HfConfigClient<NoHfConfig>,
    pub(super) cache: &'call ModelInfoCache,
}

impl ModelInfoLookup for RouterModelInfo<'_, '_> {
    async fn get_model_info(
        &self,
        model: &str,
        _model_cost: &JsonObject,
        keys: &mut ModelCostKeys,
    ) -> Option<JsonObject> {
        let request = MetadataRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        full_model_info(self.cost_map, self.resolution, self.hf, &request, keys).await
    }

    // registration calls this after every deployment; the read above caches nothing, so no pre-build record survives it
    #[cfg_attr(test, mutants::skip)]
    fn clear_caches(&self) {
        self.cache.cache_clear();
    }
}

// The tables one installed-router read borrows: its catalog snapshot, resolver, port and registration registry.
pub struct InstalledRouter<'router> {
    pub snapshot: Arc<DeploymentCatalog>,
    pub resolution: ResolutionContext<'router>,
    pub discovery: &'router DiscoveryCache,
    pub source: RouterModelMetadata<'router>,
    pub registry: MutexGuard<'router, ModelRegistry>,
}

impl<'router> InstalledRouter<'router> {
    #[must_use]
    pub fn new(router: &'router ProxyRouter) -> Self {
        let registry = router
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Self {
            snapshot: router.catalog_snapshot(),
            resolution: router.lookup.resolution(&router.lookup_snapshot),
            discovery: &router.discovery,
            source: RouterModelMetadata { router },
            registry,
        }
    }

    // the metadata the deployment read and the group aggregation both borrow
    #[must_use]
    pub fn metadata<'read, 'catalog>(
        &'read self,
        catalog: &'read CatalogSnapshot<'catalog>,
    ) -> RouterMetadata<'read, 'catalog, 'router, RouterModelMetadata<'router>> {
        RouterMetadata {
            snapshot: catalog,
            discovery: self.discovery,
            registry: &self.registry,
            resolution: &self.resolution,
            source: &self.source,
        }
    }
}

// litellm.get_model_info over the router's cost map, for the deployment rows and the group info.
pub struct RouterModelMetadata<'router> {
    pub router: &'router ProxyRouter,
}

impl ModelMetadataSource for RouterModelMetadata<'_> {
    type Error = Infallible;

    async fn get_model_info(
        &self,
        model: &str,
        keys: &mut ModelCostKeys,
    ) -> Result<Option<JsonObject>, Infallible> {
        Ok(router_model_info(self.router, model, None, keys).await)
    }
}

// The router's model info read; a trait because multiple_inherent_impl leaves ProxyRouter its one inherent impl block in router.rs.
pub trait RouterModelInfoLookup {
    #[must_use]
    fn model_info(&self, model: &str, custom_llm_provider: Option<&str>) -> Option<JsonObject>;
}

impl RouterModelInfoLookup for ProxyRouter {
    // litellm.get_model_info: the full record, or none where LiteLLM raises because the model is not mapped
    fn model_info(&self, model: &str, custom_llm_provider: Option<&str>) -> Option<JsonObject> {
        let mut keys = ModelCostKeys::default();
        router_model_info(self, model, custom_llm_provider, &mut keys)
            .now_or_never()
            .flatten()
    }
}

// The one full read under both calls: the request over the router's resolver, cost map and HTTP client.
async fn router_model_info(
    router: &ProxyRouter,
    model: &str,
    custom_llm_provider: Option<&str>,
    keys: &mut ModelCostKeys,
) -> Option<JsonObject> {
    let resolution = router.lookup.resolution(&router.lookup_snapshot);
    let request = MetadataRequest {
        model,
        custom_llm_provider,
        api_base: None,
        api_key: None,
    };
    full_model_info(&router.cost_map, &resolution, &router.hf, &request, keys).await
}

// B2225's get_model_info: the parameters, the helper metadata and the provider overlay as one record.
async fn full_model_info(
    cost_map: &ModelCostMap,
    resolution: &ResolutionContext<'_>,
    hf: &HfConfigClient<NoHfConfig>,
    request: &MetadataRequest<'_>,
    keys: &mut ModelCostKeys,
) -> Option<JsonObject> {
    let environment = model_metadata_environment(cost_map, resolution);
    let helper = HelperSources {
        environment: &environment,
        dynamic: &NoDynamicMetadata,
        hf,
    };
    let fireworks = fireworks_catalog(cost_map, request.custom_llm_provider, request.model);
    let generation = keys.generation;
    let parameters = ChatParams {
        resolution,
        cost_map,
    };
    let sources = FullMetadataSources {
        helper,
        provider_query: MetadataQuery {
            catalog: &fireworks,
            generation,
        },
        parameters: &parameters,
    };
    // MetadataCaches owns its caches, so a disabled cache stands in for the router's and serves no pre-build record
    let caches = MetadataCaches {
        full: ModelInfoCache::new(0),
        helper: ModelInfoCache::new(0),
    };
    get_model_info(request, &sources, keys, &caches)
        .await
        .ok()
        .as_ref()
        .map(record_fields)
}

// The B205 tables litellm.get_model_info reads: the cost map, the catalog's generalizations and the resolver.
fn model_metadata_environment<'environment>(
    cost_map: &'environment ModelCostMap,
    resolution: &'environment ResolutionContext<'environment>,
) -> MetadataEnvironment<'environment> {
    MetadataEnvironment {
        model_cost: &cost_map.entries,
        vertex: &cost_map.vertex,
        generalizations: &resolution.catalog.generalizations,
        resolution,
        normalizers: name_normalizers(),
    }
}

// the record a caller reads, after the cache handle hands it over
fn record_fields(handle: &ModelInfoHandle) -> JsonObject {
    handle
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .fields
        .clone()
}

// B175's provider overlays read a catalog only for fireworks_ai, and only its prefixed keys and this model
fn fireworks_catalog(
    cost_map: &ModelCostMap,
    custom_llm_provider: Option<&str>,
    model: &str,
) -> FireworksCatalog {
    let mut catalog = FireworksCatalog::new();
    if custom_llm_provider != Some("fireworks_ai") {
        return catalog;
    }
    for (key, raw) in &cost_map.entries {
        if !key.starts_with(MODEL_COST_KEY_PREFIX) && key.as_str() != model {
            continue;
        }
        let Ok(fields) = serde_json::from_str::<ModelFields>(raw.get()) else {
            continue;
        };
        catalog.insert(key.clone(), fields);
    }
    catalog
}
