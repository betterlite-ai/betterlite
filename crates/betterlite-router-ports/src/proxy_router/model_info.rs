use std::convert::Infallible;
use std::sync::{Arc, MutexGuard, PoisonError};

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::self_hosted_metadata::{SelfHostedCredentials, SelfHostedMetadata};
use betterlite_models::entry::ModelFields;
use betterlite_models::fireworks_catalog_metadata::{
    Catalog as FireworksCatalog, MODEL_COST_KEY_PREFIX,
};
use betterlite_models::full_model_metadata::cache::{MetadataCaches, ModelInfoCache};
use betterlite_models::full_model_metadata::record::ModelInfoHandle;
use betterlite_models::full_model_metadata::{FullMetadataSources, HelperSources, get_model_info};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::{
    DynamicMetadataSource, NoDynamicMetadata,
};
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_metadata_resolution::{MetadataEnvironment, MetadataRequest};
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::provider_metadata_factory::selection::MetadataQuery;
use betterlite_models::resolution::ResolutionContext;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::metadata::{
    ModelMetadataSource, RouterMetadata as InstalledRouterMetadata,
};
use futures_util::FutureExt as _;

use super::parameters::OpenAiParameters;
use super::router::ProxyRouter;

mod tests;

// The self-hosted servers a live router asks for dynamic model info, and the credentials they read.
#[derive(Clone, Debug)]
pub struct SelfHostedLookups {
    pub client: ProxiedClient,
    pub credentials: SelfHostedCredentials,
}
// Whether a router reads self-hosted metadata or only its cost map.
#[derive(Debug)]
pub enum RouterMetadata {
    // boxed to satisfy the denied clippy::large_enum_variant lint
    SelfHosted(Box<SelfHostedLookups>),
    CostMapOnly,
}
// The tables one model info read borrows: the cost map, the resolver and the Hugging Face port.
struct ModelInfoTables<'call, 'resolution> {
    cost_map: &'call ModelCostMap,
    resolution: &'call ResolutionContext<'resolution>,
    hf: &'call HfConfigClient<NoHfConfig>,
}
// litellm.get_model_info for the deployments being built, over the bundled cost map a request would read.
pub(super) struct RouterModelInfo<'call, 'resolution> {
    pub(super) cost_map: &'call ModelCostMap,
    pub(super) resolution: &'call ResolutionContext<'resolution>,
    pub(super) hf: &'call HfConfigClient<NoHfConfig>,
    pub(super) cache: &'call ModelInfoCache,
    pub(super) metadata_caches: &'call MetadataCaches,
    pub(super) metadata: &'call RouterMetadata,
}

impl ModelInfoLookup for RouterModelInfo<'_, '_> {
    async fn get_model_info(
        &self,
        model: &str,
        model_cost: &JsonObject,
        keys: &mut ModelCostKeys,
    ) -> Option<JsonObject> {
        let request = MetadataRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        let tables = ModelInfoTables {
            cost_map: self.cost_map,
            resolution: self.resolution,
            hf: self.hf,
        };
        // registration reads keep their own empty caches; each registration clears the router's read caches
        let caches = MetadataCaches {
            full: ModelInfoCache::new(0),
            helper: ModelInfoCache::new(0),
        };
        match self.metadata {
            RouterMetadata::SelfHosted(lookups) => {
                let dynamic = SelfHostedMetadata {
                    client: &lookups.client,
                    credentials: &lookups.credentials,
                    known: model_cost,
                };
                full_model_info(&tables, &dynamic, &request, keys, &caches).await
            }
            RouterMetadata::CostMapOnly => {
                full_model_info(&tables, &NoDynamicMetadata, &request, keys, &caches).await
            }
        }
    }

    // registration calls this after every deployment so no record looked up before it is served after
    fn clear_caches(&self) {
        self.cache.cache_clear();
        self.metadata_caches.full.cache_clear();
        self.metadata_caches.helper.cache_clear();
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
            resolution: router.lookup.resolution(),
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
    ) -> InstalledRouterMetadata<'read, 'catalog, 'router, RouterModelMetadata<'router>> {
        InstalledRouterMetadata {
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
    let resolution = router.lookup.resolution();
    let request = MetadataRequest {
        model,
        custom_llm_provider,
        api_base: None,
        api_key: None,
    };
    let tables = ModelInfoTables {
        cost_map: &router.cost_map,
        resolution: &resolution,
        hf: &router.hf,
    };
    let caches = &router.metadata_caches;
    match &router.metadata {
        RouterMetadata::SelfHosted(lookups) => {
            let dynamic = SelfHostedMetadata {
                client: &lookups.client,
                credentials: &lookups.credentials,
                known: &router.cost_map.entries,
            };
            full_model_info(&tables, &dynamic, &request, keys, caches).await
        }
        RouterMetadata::CostMapOnly => {
            full_model_info(&tables, &NoDynamicMetadata, &request, keys, caches).await
        }
    }
}

// B2225's get_model_info: the parameters, the helper metadata and the provider overlay as one record.
async fn full_model_info<Source: DynamicMetadataSource>(
    tables: &ModelInfoTables<'_, '_>,
    dynamic: &Source,
    request: &MetadataRequest<'_>,
    keys: &mut ModelCostKeys,
    caches: &MetadataCaches,
) -> Option<JsonObject> {
    let environment = model_metadata_environment(tables.cost_map, tables.resolution);
    let helper = HelperSources {
        environment: &environment,
        dynamic,
        hf: tables.hf,
    };
    let fireworks = fireworks_catalog(tables.cost_map, request.custom_llm_provider, request.model);
    let generation = keys.generation;
    let parameters = OpenAiParameters {
        resolution: tables.resolution,
        cost_map: tables.cost_map,
    };
    let sources = FullMetadataSources {
        helper,
        provider_query: MetadataQuery {
            catalog: &fireworks,
            generation,
        },
        parameters: &parameters,
    };
    get_model_info(request, &sources, keys, caches)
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
