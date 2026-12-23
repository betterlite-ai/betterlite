use std::collections::BTreeSet;
use std::sync::{Arc, MutexGuard, PoisonError, RwLock};

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedMetadata;
use betterlite_models::entry::ModelFields;
use betterlite_models::fireworks_catalog_metadata::{
    Catalog as FireworksCatalog, MODEL_COST_KEY_PREFIX,
};
use betterlite_models::full_model_metadata::cache::{MetadataCaches, ModelInfoCache};
use betterlite_models::full_model_metadata::{FullMetadataSources, HelperSources, get_model_info};
use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::{
    DynamicMetadataSource, NoDynamicMetadata,
};
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::{
    ModelCostMap, PotentialNamesInput, apply_aliases, potential_model_names,
};
use betterlite_models::model_metadata_resolution::{MetadataEnvironment, MetadataRequest};
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::ollama_model_metadata::KnownModelNames;
use betterlite_models::provider_metadata_factory::selection::MetadataQuery;
use betterlite_models::resolution::ResolutionContext;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::metadata::RouterMetadata as InstalledRouterMetadata;
use indexmap::IndexMap;
use serde_json::value::{RawValue, to_raw_value};

use super::parameters::OpenAiParameters;
use super::router::{ProxyRouter, RouterMetadata};

mod tests;

// The live cost entries after an in-place registration, replacing the built map's entries for reads.
pub type LiveCostEntries = RwLock<Option<Arc<IndexMap<String, Box<RawValue>>>>>;

// The tables one model info read borrows: the cost map, the live entries the static lookup reads, the resolver, the Hugging Face port and the metadata source.
pub(super) struct ModelInfoTables<'call, 'resolution> {
    pub(super) cost_map: &'call ModelCostMap,
    pub(super) model_cost: &'call IndexMap<String, Box<RawValue>>,
    pub(super) resolution: &'call ResolutionContext<'resolution>,
    pub(super) hf: &'call HfConfigClient<NoHfConfig>,
    pub(super) metadata: &'call RouterMetadata,
    pub(super) known: &'call dyn KnownModelNames,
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
        keys.lowercase_index = None;
        let request = MetadataRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        let static_cost =
            static_cost_entries(model, None, self.resolution, self.cost_map, model_cost);
        let tables = ModelInfoTables {
            cost_map: self.cost_map,
            model_cost: &static_cost,
            resolution: self.resolution,
            hf: self.hf,
            metadata: self.metadata,
            known: model_cost,
        };
        // registration reads keep their own empty caches; each registration clears the router's read caches
        let cache = MetadataCaches {
            full: ModelInfoCache::new(0),
            helper: ModelInfoCache::new(0),
        };
        let result = model_info_from_tables(&tables, &request, keys, &cache).await;
        keys.lowercase_index = None;
        result
    }

    // registration calls this after every deployment so no record looked up before it is served after
    fn clear_caches(&self) {
        self.cache.cache_clear();
        self.metadata_caches.full.cache_clear();
        self.metadata_caches.helper.cache_clear();
    }
}

// The live cost entries whose keys the static lookup of one request can match.
pub(super) fn static_cost_entries(
    model: &str,
    custom_llm_provider: Option<&str>,
    resolution: &ResolutionContext<'_>,
    cost_map: &ModelCostMap,
    model_cost: &JsonObject,
) -> IndexMap<String, Box<RawValue>> {
    let mut aliased_model = model.to_owned();
    let mut provider = custom_llm_provider.map(str::to_owned);
    apply_aliases(&mut aliased_model, &mut provider, &cost_map.vertex);
    let declared = provider
        .as_deref()
        .or_else(|| authenticating_provider(Some(&aliased_model), None).map(<&'static str>::from));
    let names = potential_model_names(&PotentialNamesInput {
        model: &aliased_model,
        custom_llm_provider: declared,
        resolution,
        normalizers: name_normalizers(),
    });
    let candidates = [
        aliased_model.as_str(),
        names.combined_model_name.as_str(),
        names.split_model.as_str(),
        names.combined_stripped_model_name.as_str(),
        names.stripped_model_name.as_str(),
        names.provider_prefixed_model_name.as_str(),
    ];
    let wanted: BTreeSet<String> = candidates.into_iter().map(str::to_lowercase).collect();
    model_cost
        .iter()
        .filter(|(key, _value)| wanted.contains(&key.to_lowercase()))
        .filter_map(|(key, value)| Some((key.as_str().to_owned(), to_raw_value(value).ok()?)))
        .collect()
}

// The metadata lookup a live deployment registration runs before ModelRegistry seeds its cost entries.
pub async fn live_registration_info(
    router: &ProxyRouter,
    model: &str,
    model_cost: &JsonObject,
    keys: &mut ModelCostKeys,
) -> Option<JsonObject> {
    let resolution = router.lookup.resolution();
    let lookup = RouterModelInfo {
        cost_map: &router.cost_map,
        resolution: &resolution,
        hf: &router.hf,
        cache: &router.model_info_cache,
        metadata_caches: &router.metadata_caches,
        metadata: &router.metadata,
    };
    lookup.get_model_info(model, model_cost, keys).await
}

// B175's provider overlays read a catalog only for fireworks_ai, and only its prefixed keys and this model
pub(super) fn fireworks_catalog(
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

// The router's model info read; a trait because multiple_inherent_impl leaves ProxyRouter its one inherent impl block in router.rs.
pub trait RouterModelInfoLookup {
    #[must_use]
    fn model_info(&self, model: &str, custom_llm_provider: Option<&str>) -> Option<JsonObject>;
}

// The full record from one table set, over the router's self-hosted source or no dynamic source at all.
pub(super) async fn model_info_from_tables(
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
            full_model_info(tables, &dynamic, request, keys, caches).await
        }
        RouterMetadata::CostMapOnly => {
            full_model_info(tables, &NoDynamicMetadata, request, keys, caches).await
        }
    }
}

// B2225's get_model_info: the parameters, the helper metadata and the provider overlay as one record.
async fn full_model_info<Source>(
    tables: &ModelInfoTables<'_, '_>,
    dynamic: &Source,
    request: &MetadataRequest<'_>,
    keys: &mut ModelCostKeys,
    caches: &MetadataCaches,
) -> Option<JsonObject>
where
    Source: DynamicMetadataSource,
{
    let environment = MetadataEnvironment {
        model_cost: tables.model_cost,
        vertex: &tables.cost_map.vertex,
        generalizations: &tables.resolution.catalog.generalizations,
        resolution: tables.resolution,
        normalizers: name_normalizers(),
    };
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
    let info = get_model_info(request, &sources, keys, caches).await.ok()?;
    Some(
        info.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fields
            .clone(),
    )
}
