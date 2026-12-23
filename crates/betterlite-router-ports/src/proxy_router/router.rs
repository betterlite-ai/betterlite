use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::types::RouterSettings;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_core::cost::completion::lookup::{CatalogLookup as ModelCostLookup, NoHfConfig};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_models::full_model_metadata::cache::{MetadataCaches, ModelInfoCache};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataRequest;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::deployment_model_info::metadata::ModelMetadataSource;
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::model_group_lookups::access_groups::AccessGroups;
use betterlite_router::model_group_lookups::group_info::GroupInfoCache;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::routing_plugins::{RoutingPlugin, TierPlugins};
use betterlite_router::search_tool_routing::entry::SearchToolList;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use serde_json::value::RawValue;

use super::build::{hf_client, inferred_names, log_initialized_models};
use super::construction::{BundledTables, CatalogIndexes, build_catalog};
use super::error::ProxyRouterError;
use super::model_info::{
    LiveCostEntries, ModelInfoTables, RouterModelInfo, RouterModelInfoLookup, RouterModelMetadata,
    model_info_from_tables,
};
use super::parts::RouterParts;

// inferred_provider behind the wildcard lookup, boxed so the router outlives the lookup that answers it
pub type InferredProvider = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

// A cached group info entry per named group; DEFAULT_MAX_LRU_CACHE_SIZE in LiteLLM's router.
const GROUP_INFO_CAPACITY: i64 = 64;

// The same size for the resolved model info behind cached_deployment_model_info, its own lru in LiteLLM.
const MODEL_INFO_CAPACITY: i64 = 64;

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

// The proxy's one router: the catalog behind one lock, the router settings, the shared search tools, the response-cache flag and the usage Redis.
pub struct ProxyRouter {
    pub catalog: RwLock<Arc<DeploymentCatalog>>,
    pub aliases: AliasMap,
    pub routing_groups: RoutingGroupIndex,
    pub group_info: GroupInfoCache,
    pub access_groups: AccessGroups,
    pub discovery: DiscoveryCache,
    pub registry: Mutex<ModelRegistry>,
    pub cost_map: ModelCostMap,
    pub fast_mode: RawCatalog,
    pub inferred: InferredProvider,
    pub lookup: Arc<ModelCostLookup>,
    pub hf: HfConfigClient<NoHfConfig>,
    // the resolved model info behind cached_deployment_model_info and the group info read
    pub model_info_cache: ModelInfoCache,
    // _cached_get_model_info and _cached_get_model_info_helper, cleared by every registration
    pub metadata_caches: MetadataCaches,
    // self-hosted reads for the live router, or the cost map only for config copies
    pub metadata: RouterMetadata,
    // the live cost entries after an in-place registration, replacing the built map's entries for reads
    pub live_cost: LiveCostEntries,
    // every reader shares the list the router was built with
    pub search_tools: Arc<SearchToolList>,
    pub settings: RouterSettings,
    pub cache_responses: AtomicBool,
    pub redis: RwLock<Option<Arc<RedisCache>>>,
    // startup's resolved operator plugins: router_settings.plugins in order, and each complexity router's own by its deployment id
    pub routing_plugins: Vec<Arc<dyn RoutingPlugin>>,
    pub tier_plugins: BTreeMap<String, TierPlugins>,
}

impl ProxyRouter {
    // Router.__init__ over the proxy's values: the catalog and its indexes, the aliases, the routing groups and the shared services behind them.
    pub fn build(parts: RouterParts) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.entries);
        Self::build_with(parts, RouterMetadata::CostMapOnly)
    }

    // The live router asks the self-hosted servers for metadata through the proxy's outbound client.
    pub fn build_live(
        parts: RouterParts,
        lookups: SelfHostedLookups,
    ) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.entries);
        Self::build_with(parts, RouterMetadata::SelfHosted(Box::new(lookups)))
    }

    fn build_with(parts: RouterParts, metadata: RouterMetadata) -> Result<Self, ProxyRouterError> {
        let mut bundled = BundledTables::load(&parts.entries)?;
        let (hf, model_info_cache) = (hf_client(), ModelInfoCache::new(MODEL_INFO_CAPACITY));
        let metadata_caches = MetadataCaches {
            full: ModelInfoCache::new(MODEL_INFO_CAPACITY),
            helper: ModelInfoCache::new(MODEL_INFO_CAPACITY),
        };
        let model_info = RouterModelInfo {
            cost_map: &bundled.cost_map,
            resolution: &bundled.lookup.resolution(),
            hf: &hf,
            cache: &model_info_cache,
            metadata_caches: &metadata_caches,
            metadata: &metadata,
        };
        let (catalog, cost_map) = build_catalog(&parts, &model_info, &mut bundled.registry)?;
        let indexes = CatalogIndexes::new(&parts, &catalog)?;
        Ok(Self {
            catalog: RwLock::new(catalog),
            aliases: alias::from_config(&parts.model_group_alias),
            routing_groups: indexes.routing_groups,
            group_info: GroupInfoCache::new(GROUP_INFO_CAPACITY),
            access_groups: AccessGroups::default(),
            discovery: indexes.discovery,
            registry: Mutex::new(bundled.registry),
            cost_map,
            fast_mode: serde_json::from_slice(&bundled.bytes)?,
            inferred: inferred_names(Arc::clone(&bundled.lookup)),
            lookup: bundled.lookup,
            hf,
            model_info_cache,
            metadata_caches,
            metadata,
            live_cost: RwLock::new(None),
            search_tools: Arc::new(SearchToolList::new(parts.search_tools)),
            settings: parts.settings,
            cache_responses: AtomicBool::new(parts.cache_responses),
            redis: RwLock::new(None),
            routing_plugins: Vec::new(),
            tier_plugins: BTreeMap::new(),
        })
    }

    // switch_on_llm_response_caching: the flag only ever turns on, after the cache it names exists.
    pub fn enable_cache_responses(&self) {
        if self.cache_responses.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::debug!("Set router.cache_responses=True after initializing cache");
    }

    // The usage Redis reaches the router only while its cache has none.
    #[must_use]
    pub fn attach_redis(&self, client: Arc<RedisCache>) -> bool {
        let mut redis = self.redis.write().unwrap_or_else(PoisonError::into_inner);
        if redis.is_some() {
            return false;
        }
        *redis = Some(client);
        true
    }

    #[must_use]
    pub fn redis_cache(&self) -> Option<Arc<RedisCache>> {
        self.redis
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    // The deployments of one consistent moment; a writer swaps in the next catalog and keeps this one readable.
    #[must_use]
    pub fn catalog_snapshot(&self) -> Arc<DeploymentCatalog> {
        Arc::clone(&self.catalog.read().unwrap_or_else(PoisonError::into_inner))
    }

    // CatalogQueries over the snapshot and the router's live lookup handles.
    #[must_use]
    pub fn catalog_queries<'router>(
        &'router self,
        snapshot: &'router DeploymentCatalog,
    ) -> CatalogQueries<'router> {
        CatalogQueries {
            lookup: CatalogLookup {
                catalog: snapshot,
                model_group_alias: &self.aliases,
                routing_groups: &self.routing_groups,
                inferred_provider: &*self.inferred,
            },
            access_groups: &self.access_groups,
            group_info: &self.group_info,
        }
    }

    // Router.model_group_alias as the policy engine reads it: each alias with the group it resolves to.
    #[must_use]
    pub fn model_group_aliases(&self) -> Vec<(String, String)> {
        self.aliases
            .iter()
            .filter_map(|(alias, target)| {
                target
                    .resolved()
                    .map(|model| (alias.clone(), model.to_owned()))
            })
            .collect()
    }

    // Replaces the static entries reads use after an in-place registration changes the registry's cost map.
    pub fn store_live_cost(&self, model_cost: &JsonObject) {
        let Ok(bytes) = serde_json::to_vec(model_cost) else {
            tracing::warn!("the live model cost could not be encoded");
            return;
        };
        let Ok(entries) = serde_json::from_slice::<IndexMap<String, Box<RawValue>>>(&bytes) else {
            tracing::warn!("the live model cost could not be decoded");
            return;
        };
        let mut live = self
            .live_cost
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *live = Some(Arc::new(entries));
    }
}

// The router's ModelMetadataSource over the live and bundled cost entries.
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
    let snapshot = router
        .live_cost
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let static_cost = snapshot.as_deref().unwrap_or(&router.cost_map.entries);
    let tables = ModelInfoTables {
        cost_map: &router.cost_map,
        model_cost: static_cost,
        resolution: &resolution,
        hf: &router.hf,
        metadata: &router.metadata,
        known: static_cost,
    };
    model_info_from_tables(&tables, &request, keys, &router.metadata_caches).await
}

impl fmt::Debug for ProxyRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyRouter")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}
