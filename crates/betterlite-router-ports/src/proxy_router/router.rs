use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_core::cost::completion::lookup::{CatalogLookup as ModelCostLookup, NoHfConfig};
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_models::source::CatalogStore;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::model_group_lookups::access_groups::AccessGroups;
use betterlite_router::model_group_lookups::group_info::GroupInfoCache;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::routing_plugins::{RoutingPlugin, TierPlugins};
use betterlite_router::search_tool_routing::entry::SearchToolList;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde_json::value::RawValue;

use super::build::{
    CatalogIndexes, SeededTables, hf_client, inferred_names, log_initialized_models,
};
use super::construction::{RegisteredCost, build_catalog, registered_cost};
use super::error::ProxyRouterError;
use super::model_info::live_snapshot::LiveCostSnapshot;
use super::model_info::{LiveSources, RouterMetadata, RouterModelInfo};
use super::parts::RouterParts;

// inferred_provider behind the wildcard lookup, boxed so the router outlives the lookup that answers it
pub type InferredProvider = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

// A cached group info entry per named group; DEFAULT_MAX_LRU_CACHE_SIZE in LiteLLM's router.
const GROUP_INFO_CAPACITY: i64 = 64;

// The same size for the resolved model info behind cached_deployment_model_info, its own lru in LiteLLM.
const MODEL_INFO_CAPACITY: i64 = 64;

// The proxy's one router: the catalog behind one lock, the router settings, the shared search tools, the response-cache flag and the usage Redis.
pub struct ProxyRouter {
    pub catalog: RwLock<Arc<DeploymentCatalog>>,
    pub aliases: AliasMap,
    pub routing_groups: RoutingGroupIndex,
    pub group_info: GroupInfoCache,
    pub access_groups: AccessGroups,
    pub discovery: DiscoveryCache,
    pub registry: Mutex<ModelRegistry>,
    // the registry's model_cost with every registration and its fast mode records, swapped together after an upsert or a cost map swap
    pub cost_map: RwLock<Arc<RegisteredCost>>,
    pub inferred: InferredProvider,
    // over the server's one store, so each read resolves against the map loaded at that moment
    pub lookup: Arc<ModelCostLookup>,
    pub hf: HfConfigClient<NoHfConfig>,
    // self-hosted reads for the live router, or the cost map only for config copies
    pub metadata: RouterMetadata,
    // the live cost entries and the read caches built from them, swapped together after an in-place registration
    pub live_cost: RwLock<Arc<LiveCostSnapshot>>,
    // what a swap's retry of the entries whose provider did not resolve reads again, as _create_deployment did at build
    pub construction: RouterConstruction,
    pub timezones: TimeZoneDatabase,
    // every reader shares the list the router was built with
    pub search_tools: Arc<SearchToolList>,
    pub settings: RouterSettings,
    pub cache_responses: AtomicBool,
    pub redis: RwLock<Option<Arc<RedisCache>>>,
    // startup's resolved operator plugins: router_settings.plugins in order, and each complexity router's own by its deployment id
    pub routing_plugins: Vec<Arc<dyn RoutingPlugin>>,
    pub tier_plugins: BTreeMap<String, TierPlugins>,
    // the router_settings values update_settings applied at runtime, empty until the database sync runs
    pub applied: RwLock<Arc<AppliedSettings>>,
}

impl ProxyRouter {
    // Router.__init__ over the proxy's values, for tests and oracle helpers: a store over the bundled map that no reload swaps.
    pub fn build(parts: RouterParts) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.entries);
        let bundled = Arc::new(CatalogStore::bundled());
        Self::build_with(parts, bundled, RouterMetadata::CostMapOnly)
    }

    // A config copy over the server's store, so its reads follow a swap; only its cost map answers metadata.
    pub fn build_over(
        parts: RouterParts,
        model_cost: Arc<CatalogStore>,
    ) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.entries);
        Self::build_with(parts, model_cost, RouterMetadata::CostMapOnly)
    }

    // The live router asks the self-hosted servers for metadata through the proxy's outbound client.
    pub fn build_live(parts: RouterParts, live: LiveSources) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.entries);
        let metadata = RouterMetadata::SelfHosted(Box::new(live.lookups));
        Self::build_with(parts, live.model_cost, metadata)
    }

    fn build_with(
        parts: RouterParts,
        model_cost: Arc<CatalogStore>,
        metadata: RouterMetadata,
    ) -> Result<Self, ProxyRouterError> {
        let mut seeded = SeededTables::over(&parts, model_cost)?;
        let hf = hf_client();
        let snapshot = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
        let (catalog, cost_map) = {
            let model_info = RouterModelInfo {
                cost_map: &seeded.loaded.cost_map,
                resolution: &seeded.lookup.resolution(&seeded.loaded),
                hf: &hf,
                snapshot: &snapshot,
                metadata: &metadata,
            };
            build_catalog(&parts, &model_info, &mut seeded.registry)?
        };
        let indexes = CatalogIndexes::new(&parts, &catalog)?;
        Ok(Self {
            catalog: RwLock::new(catalog),
            aliases: alias::from_config(&parts.model_group_alias),
            routing_groups: indexes.routing_groups,
            group_info: GroupInfoCache::new(GROUP_INFO_CAPACITY),
            access_groups: AccessGroups::default(),
            discovery: indexes.discovery,
            registry: Mutex::new(seeded.registry),
            cost_map: RwLock::new(cost_map),
            inferred: inferred_names(Arc::clone(&seeded.lookup)),
            lookup: seeded.lookup,
            hf,
            metadata,
            live_cost: RwLock::new(Arc::new(snapshot)),
            construction: parts.construction,
            timezones: parts.timezones,
            search_tools: Arc::new(SearchToolList::new(parts.search_tools)),
            settings: parts.settings,
            cache_responses: AtomicBool::new(parts.cache_responses),
            redis: RwLock::new(None),
            routing_plugins: Vec::new(),
            tier_plugins: BTreeMap::new(),
            applied: RwLock::new(Arc::new(AppliedSettings::default())),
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
        let held = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        let snapshot = Arc::clone(&held);
        drop(held);
        snapshot
    }

    // The runtime router_settings of this moment; the next update swaps in a new value and keeps this one readable.
    #[must_use]
    pub fn applied_settings(&self) -> Arc<AppliedSettings> {
        let held = self.applied.read().unwrap_or_else(PoisonError::into_inner);
        let applied = Arc::clone(&held);
        drop(held);
        applied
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

    // The cost map of one consistent moment; refresh_cost_map swaps in the next one and keeps this one readable.
    #[must_use]
    pub fn cost_map_snapshot(&self) -> Arc<ModelCostMap> {
        let held = self.cost_map.read().unwrap_or_else(PoisonError::into_inner);
        let map = Arc::clone(&held.map);
        drop(held);
        map
    }

    // The fast mode records read from the same moment's map as cost_map_snapshot.
    #[must_use]
    pub fn fast_mode_snapshot(&self) -> Arc<RawCatalog> {
        let held = self.cost_map.read().unwrap_or_else(PoisonError::into_inner);
        let fast_mode = Arc::clone(&held.fast_mode);
        drop(held);
        fast_mode
    }

    // Swaps in the tables rebuilt from the registry; the caller swaps the live snapshot after it, so its caches never hold a record of the old map.
    pub fn refresh_cost_map(&self, registry: &ModelRegistry) -> Result<(), ProxyRouterError> {
        let rebuilt = registered_cost(registry)?;
        *self
            .cost_map
            .write()
            .unwrap_or_else(PoisonError::into_inner) = rebuilt;
        Ok(())
    }

    // The live cost entries and read caches of one consistent moment; store_live_cost swaps in the next snapshot.
    #[must_use]
    pub fn live_snapshot(&self) -> Arc<LiveCostSnapshot> {
        let held = self
            .live_cost
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let snapshot = Arc::clone(&held);
        drop(held);
        snapshot
    }

    // Replaces the static entries and read caches reads use after an in-place registration changes the registry's cost map.
    pub fn store_live_cost(&self, model_cost: &JsonObject) {
        let Ok(bytes) = serde_json::to_vec(model_cost) else {
            tracing::warn!("the live model cost could not be encoded");
            return;
        };
        let Ok(entries) = serde_json::from_slice::<IndexMap<String, Box<RawValue>>>(&bytes) else {
            tracing::warn!("the live model cost could not be decoded");
            return;
        };
        let snapshot = LiveCostSnapshot::new(Some(Arc::new(entries)), MODEL_INFO_CAPACITY);
        let mut live = self
            .live_cost
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *live = Arc::new(snapshot);
    }
}

impl fmt::Debug for ProxyRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyRouter")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}
