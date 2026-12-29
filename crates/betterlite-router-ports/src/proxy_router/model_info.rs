use std::cell::OnceCell;
use std::convert::Infallible;
use std::sync::{Arc, MutexGuard, PoisonError};

use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::self_hosted_metadata::{SelfHostedCredentials, SelfHostedMetadata};
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::cache::{MetadataCaches, ModelInfoCache};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataRequest;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::ollama_model_metadata::KnownModelNames;
use betterlite_models::resolution::ResolutionContext;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::metadata::{
    ModelMetadataSource, RouterMetadata as InstalledRouterMetadata,
};
use betterlite_router::model_catalog_lookup::fields::text;
use futures_util::FutureExt as _;

use super::construction::RouterCosts;
use super::router::ProxyRouter;
use live_snapshot::LiveCostSnapshot;
use record::{RecordTables, full_model_info};
use tables::static_cost_entries;

pub mod live_snapshot;
mod parameters;
pub mod record;
pub mod tables;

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

// The full and helper metadata caches, both sized to one capacity.
#[must_use]
pub fn model_info_caches(capacity: i64) -> MetadataCaches {
    MetadataCaches {
        full: ModelInfoCache::new(capacity),
        helper: ModelInfoCache::new(capacity),
    }
}

// The tables one model info read borrows: the record's tables, the metadata source and the names its static check knows.
struct ModelInfoTables<'call, 'resolution> {
    record: RecordTables<'call, 'resolution>,
    metadata: &'call RouterMetadata,
    known: &'call dyn KnownModelNames,
}
// litellm.get_model_info for the deployments being built, over the adopted cost map.
pub(super) struct RouterModelInfo<'call, 'resolution, Source = RouterMetadata> {
    pub(super) cost_map: &'call ModelCostMap,
    pub(super) resolution: &'call ResolutionContext<'resolution>,
    pub(super) hf: &'call HfConfigClient<NoHfConfig>,
    pub(super) snapshot: &'call LiveCostSnapshot,
    pub(super) metadata: &'call Source,
}

pub(super) trait RegistrationSource: Sync {
    fn source(&self) -> (&RouterMetadata, Option<&PriceLookup<'_>>);
}

impl RegistrationSource for RouterMetadata {
    fn source(&self) -> (&Self, Option<&PriceLookup<'_>>) {
        (self, None)
    }
}

pub(super) struct PriceLookup<'call> {
    pub(super) azure: &'call ResolutionContext<'call>,
    pub(super) provider: Option<&'call str>,
}

impl RegistrationSource for PriceLookup<'_> {
    fn source(&self) -> (&RouterMetadata, Option<&PriceLookup<'_>>) {
        (&RouterMetadata::CostMapOnly, Some(self))
    }
}

impl<Source: RegistrationSource> ModelInfoLookup for RouterModelInfo<'_, '_, Source> {
    async fn get_model_info(
        &self,
        model: &str,
        model_cost: &JsonObject,
        keys: &mut ModelCostKeys,
    ) -> Option<JsonObject> {
        keys.lowercase_index = None;
        let (metadata, pricing) = self.metadata.source();
        let provider = pricing.and_then(|price| price.provider);
        let resolution = pricing
            .filter(|price| price.azure.catalog.entries.contains_key(model))
            .map_or(self.resolution, |price| price.azure);
        let request = MetadataRequest {
            model,
            custom_llm_provider: provider,
            api_base: None,
            api_key: None,
        };
        let static_cost =
            static_cost_entries(model, provider, resolution, self.cost_map, model_cost);
        let tables = ModelInfoTables {
            record: RecordTables {
                cost_map: self.cost_map,
                model_cost: &static_cost,
                resolution,
                hf: self.hf,
            },
            metadata,
            known: model_cost,
        };
        // registration reads keep their own empty caches; each registration clears the router's read caches
        let cache = model_info_caches(0);
        let result = model_info_from_tables(&tables, &request, keys, &cache).await;
        keys.lowercase_index = None;
        result
    }

    // registration calls this after every deployment so no record looked up before it is served after
    fn clear_caches(&self) {
        self.snapshot.clear_caches();
    }
}

// The tables one installed-router read borrows: its catalog snapshot, resolver, port and registration registry.
pub struct InstalledRouter<'router, 'view> {
    pub costs: Arc<RouterCosts>,
    pub context: OnceCell<ResolutionContext<'view>>,
    pub snapshot: Arc<DeploymentCatalog>,
    // Fixed SDK callers borrow this field directly. Metadata resolves over the locked registry's catalog.
    pub resolution: ResolutionContext<'router>,
    pub discovery: &'router DiscoveryCache,
    pub source: RouterModelMetadata<'router>,
    pub registry: MutexGuard<'router, ModelRegistry>,
}

impl<'router, 'view> InstalledRouter<'router, 'view> {
    #[must_use]
    pub fn new(router: &'router ProxyRouter) -> Self {
        let registry = router
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let costs = router.costs();
        let mut snapshot = router.catalog_snapshot();
        // Groups share one resolver. Apply the Azure tie-breaker only to their private deployment view.
        if !costs.overlap.entries.is_empty() {
            for row in &mut Arc::make_mut(&mut snapshot).models {
                let params = &mut row.litellm_params;
                if let Some(model) = text(params, "model")
                    && costs.overlap.entries.contains_key(model)
                {
                    let openai = Json::Text("openai".to_owned());
                    params.insert("custom_llm_provider".to_owned(), openai);
                }
            }
        }
        Self {
            costs,
            context: OnceCell::new(),
            snapshot,
            resolution: router.lookup.resolution(&router.lookup_snapshot),
            discovery: &router.discovery,
            source: RouterModelMetadata { router },
            registry,
        }
    }

    // the metadata the deployment read and the group aggregation both borrow
    #[must_use]
    pub fn metadata<'read, 'catalog>(
        &'view self,
        catalog: &'read CatalogSnapshot<'catalog>,
    ) -> InstalledRouterMetadata<'read, 'catalog, 'view, RouterModelMetadata<'router>>
    where
        'view: 'read,
    {
        let resolution = self
            .context
            .get_or_init(|| self.costs.resolution(&self.source.router.lookup, ""));
        InstalledRouterMetadata {
            snapshot: catalog,
            discovery: self.discovery,
            registry: &self.registry,
            resolution,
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
    let snapshot = router.live_snapshot();
    // Load the map after its cache so the cache can never serve an older price.
    let costs = router.costs();
    let request = MetadataRequest {
        model,
        custom_llm_provider,
        api_base: None,
        api_key: None,
    };
    let resolution = costs.resolution(&router.lookup, model);
    let static_cost = snapshot.entries.as_deref().unwrap_or(&costs.map.entries);
    let tables = ModelInfoTables {
        record: RecordTables {
            cost_map: &costs.map,
            model_cost: static_cost,
            resolution: &resolution,
            hf: &router.hf,
        },
        metadata: &router.metadata,
        known: static_cost,
    };
    model_info_from_tables(&tables, &request, keys, &snapshot.metadata_caches).await
}

// The full record from one table set, over the router's self-hosted source or no dynamic source at all.
async fn model_info_from_tables(
    tables: &ModelInfoTables<'_, '_>,
    request: &MetadataRequest<'_>,
    keys: &mut ModelCostKeys,
    caches: &MetadataCaches,
) -> Option<JsonObject> {
    match tables.metadata {
        RouterMetadata::SelfHosted(lookups) => {
            let dynamic = SelfHostedMetadata {
                client: &lookups.client,
                credentials: &lookups.credentials,
                known: tables.known,
            };
            full_model_info(&tables.record, &dynamic, request, keys, caches).await
        }
        RouterMetadata::CostMapOnly => {
            full_model_info(&tables.record, &NoDynamicMetadata, request, keys, caches).await
        }
    }
}
