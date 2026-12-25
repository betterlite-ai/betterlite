use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::types::RouterSettings;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_core::cost::completion::lookup::{CatalogLookup as ModelCostLookup, NoHfConfig};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::ModelRegistry;
use betterlite_models::source::CatalogSnapshot as LookupSnapshot;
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

use super::build::{
    hf_client, inferred_names, log_initialized_models, model_cost_lookup, routing_group_index,
    seeded_registry,
};
use super::construction::build_catalog;
use super::error::ProxyRouterError;
use super::model_info::RouterModelInfo;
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
    pub cost_map: ModelCostMap,
    pub fast_mode: RawCatalog,
    pub inferred: InferredProvider,
    pub lookup: Arc<ModelCostLookup>,
    // the lookup's private store holds this one snapshot, which no reload swaps, so resolution contexts borrow it for the router's lifetime
    pub lookup_snapshot: Arc<LookupSnapshot>,
    pub hf: HfConfigClient<NoHfConfig>,
    // the resolved model info behind cached_deployment_model_info and the group info read
    pub model_info_cache: ModelInfoCache,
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
    // Router.__init__ over the proxy's values: the catalog and its indexes, the aliases, the routing groups and the shared services behind them.
    pub fn build(parts: RouterParts) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.entries);
        let bytes = (BundledCatalog::default().asset)()?;
        // the lookup resolves against every config entry's name, before the update names any deployment
        let lookup = Arc::new(model_cost_lookup(&bytes, &parts)?);
        let lookup_snapshot = lookup.model_cost.load();
        let mut registry = seeded_registry(&bytes)?;
        let hf = hf_client();
        let model_info_cache = ModelInfoCache::new(MODEL_INFO_CAPACITY);
        let model_info = RouterModelInfo {
            cost_map: &lookup_snapshot.cost_map,
            resolution: &lookup.resolution(&lookup_snapshot),
            hf: &hf,
            cache: &model_info_cache,
        };
        let (catalog, cost_map) = build_catalog(&parts, &model_info, &mut registry)?;
        // LiteLLM's known_model_names holds the deployments it created, not every config entry
        let known: BTreeSet<String> = catalog.name_index.keys().cloned().collect();
        let routing_groups = routing_group_index(&parts, &known)?;
        let discovery = DiscoveryCache::for_deployments(catalog.models.len());
        Ok(Self {
            catalog: RwLock::new(catalog),
            aliases: alias::from_config(&parts.model_group_alias),
            routing_groups,
            group_info: GroupInfoCache::new(GROUP_INFO_CAPACITY),
            access_groups: AccessGroups::default(),
            discovery,
            registry: Mutex::new(registry),
            cost_map,
            fast_mode: serde_json::from_slice(&bytes)?,
            inferred: inferred_names(Arc::clone(&lookup)),
            lookup,
            lookup_snapshot,
            hf,
            model_info_cache,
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
        let redis = self.redis.read().unwrap_or_else(PoisonError::into_inner);
        let client = redis.clone();
        drop(redis);
        client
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
}

impl fmt::Debug for ProxyRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyRouter")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}
