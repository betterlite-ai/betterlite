use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::types::RouterSettings;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_core::cost::completion::lookup::{CatalogLookup as ModelCostLookup, NoHfConfig};
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_models::source::CatalogSnapshot;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::types::{CatalogMatch, LookupRequest};
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::model_group_lookups::access_groups::AccessGroups;
use betterlite_router::model_group_lookups::group_info::GroupInfoCache;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_plugins::{RoutingPlugin, TierPlugins};
use betterlite_router::search_tool_routing::entry::SearchToolList;
use indexmap::IndexMap;
use serde_json::value::RawValue;

use super::build::{
    BundledTables, CatalogIndexes, GROUP_INFO_CAPACITY, MODEL_INFO_CAPACITY, hf_client,
    inferred_names, log_initialized_models, resolve_embedding_candidates,
};
use super::construction::{build_catalog, registered_cost_map};
use super::error::ProxyRouterError;
use super::indexes::RouterIndexes;
use super::model_info::live_snapshot::LiveCostSnapshot;
use super::model_info::{RouterMetadata, RouterModelInfo, SelfHostedLookups};
use super::parts::RouterParts;

// inferred_provider behind the wildcard lookup, boxed so the router outlives the lookup that answers it
pub type InferredProvider = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

// The proxy's one router: the catalog behind one lock, the router settings, the shared search tools, the response-cache flag and the usage Redis.
pub struct ProxyRouter {
    pub catalog: RwLock<Arc<DeploymentCatalog>>,
    pub indexes: RwLock<Arc<RouterIndexes>>,
    pub group_info: GroupInfoCache,
    pub access_groups: AccessGroups,
    pub discovery: DiscoveryCache,
    pub registry: Mutex<ModelRegistry>,
    // the registry's model_cost with every registration, swapped after a runtime upsert changes it
    pub cost_map: RwLock<Arc<ModelCostMap>>,
    pub fast_mode: RawCatalog,
    pub inferred: InferredProvider,
    pub lookup: Arc<ModelCostLookup>,
    // Installed router contexts borrow the same fixed snapshot that seeded the private registry.
    pub lookup_snapshot: Arc<CatalogSnapshot>,
    pub hf: HfConfigClient<NoHfConfig>,
    // self-hosted reads for the live router, or the cost map only for config copies
    pub metadata: RouterMetadata,
    // the live cost entries and the read caches built from them, swapped together after an in-place registration
    pub live_cost: RwLock<Arc<LiveCostSnapshot>>,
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
        Self::build_with(parts, RouterMetadata::CostMapOnly, Vec::new())
    }

    // The live router asks the self-hosted servers for metadata through the proxy's outbound client.
    pub fn build_live(
        parts: RouterParts,
        lookups: SelfHostedLookups,
    ) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.entries);
        let metadata = RouterMetadata::SelfHosted(Box::new(lookups));
        Self::build_with(parts, metadata, Vec::new())
    }

    pub fn build_registered(
        parts: RouterParts,
        metadata: RouterMetadata,
        custom_providers: Vec<String>,
    ) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.entries);
        Self::build_with(parts, metadata, custom_providers)
    }

    fn build_with(
        parts: RouterParts,
        metadata: RouterMetadata,
        custom_providers: Vec<String>,
    ) -> Result<Self, ProxyRouterError> {
        let mut bundled = BundledTables::load(&parts, custom_providers)?;
        let hf = hf_client();
        let snapshot = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
        let lookup_snapshot = bundled.lookup.model_cost.load();
        let model_info = RouterModelInfo {
            cost_map: &bundled.cost_map,
            resolution: &bundled.lookup.resolution(&lookup_snapshot),
            hf: &hf,
            snapshot: &snapshot,
            metadata: &metadata,
        };
        let (catalog, cost_map) = build_catalog(&parts, &model_info, &mut bundled.registry)?;
        let indexes = CatalogIndexes::new(&parts, &catalog)?;
        Ok(Self {
            catalog: RwLock::new(catalog),
            indexes: RwLock::new(Arc::new(RouterIndexes {
                aliases: alias::from_config(&parts.model_group_alias),
                routing_groups: indexes.routing_groups,
            })),
            group_info: GroupInfoCache::new(GROUP_INFO_CAPACITY),
            access_groups: AccessGroups::default(),
            discovery: indexes.discovery,
            registry: Mutex::new(bundled.registry),
            cost_map: RwLock::new(cost_map),
            fast_mode: serde_json::from_slice(&bundled.bytes)?,
            inferred: inferred_names(Arc::clone(&bundled.lookup)),
            lookup: bundled.lookup,
            lookup_snapshot,
            hf,
            metadata,
            live_cost: RwLock::new(Arc::new(snapshot)),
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

    #[must_use]
    pub fn indexes_snapshot(&self) -> Arc<RouterIndexes> {
        let held = self.indexes.read().unwrap_or_else(PoisonError::into_inner);
        let indexes = Arc::clone(&held);
        drop(held);
        indexes
    }

    // CatalogQueries over the snapshot and the router's live lookup handles.
    #[must_use]
    pub fn catalog_queries<'router>(
        &'router self,
        snapshot: &'router DeploymentCatalog,
        indexes: &'router RouterIndexes,
    ) -> CatalogQueries<'router> {
        CatalogQueries {
            lookup: CatalogLookup {
                catalog: snapshot,
                model_group_alias: &indexes.aliases,
                routing_groups: &indexes.routing_groups,
                inferred_provider: &*self.inferred,
            },
            access_groups: &self.access_groups,
            group_info: &self.group_info,
        }
    }

    pub fn resolve_candidates(
        &self,
        snapshot: &DeploymentCatalog,
        indexes: &RouterIndexes,
        request: &LookupRequest<'_>,
    ) -> Result<CatalogMatch, CatalogLookupError> {
        let queries = self.catalog_queries(snapshot, indexes);
        let admitted = queries.is_recognized_model(request.model)
            || snapshot.model_names.iter().any(|name| name.contains('*'));
        resolve_embedding_candidates(self, snapshot, indexes, request, admitted)
    }

    // Router.model_group_alias as the policy engine reads it: each alias with the group it resolves to.
    #[must_use]
    pub fn model_group_aliases(&self) -> Vec<(String, String)> {
        self.indexes_snapshot()
            .aliases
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
        let snapshot = Arc::clone(&held);
        drop(held);
        snapshot
    }

    // Swaps in the map rebuilt from the registry; the caller swaps the live snapshot after it, so its caches never hold a record of the old map.
    pub fn refresh_cost_map(&self, registry: &ModelRegistry) -> Result<(), ProxyRouterError> {
        let rebuilt = registered_cost_map(registry)?;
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
