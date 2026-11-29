use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_config::types::RouterSettings;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_core::cost::completion::lookup::{CatalogLookup as ModelCostLookup, NoHfConfig};
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::ModelRegistry;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::catalog_queries::CatalogQueries;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::model_group_lookups::access_groups::AccessGroups;
use betterlite_router::model_group_lookups::group_info::GroupInfoCache;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::search_tool_routing::entry::SearchToolList;

// The proxy's one router: the catalog behind one lock, the router settings, the shared search tools, the response-cache flag and the usage Redis.
pub struct ProxyRouter {
    pub(crate) catalog: RwLock<Arc<DeploymentCatalog>>,
    pub(crate) aliases: AliasMap,
    pub(crate) routing_groups: RoutingGroupIndex,
    pub(crate) group_info: GroupInfoCache,
    pub(crate) access_groups: AccessGroups,
    pub(crate) discovery: DiscoveryCache,
    pub(crate) registry: Mutex<ModelRegistry>,
    pub(crate) cost_map: ModelCostMap,
    pub(crate) fast_mode: RawCatalog,
    pub(crate) inferred: Box<dyn Fn(&str) -> Option<String> + Send + Sync>,
    pub(crate) lookup: Arc<ModelCostLookup>,
    pub(crate) hf: HfConfigClient<NoHfConfig>,
    // the resolved model info behind cached_deployment_model_info and the group info read
    pub(crate) model_info_cache: ModelInfoCache,
    search_tools: Arc<SearchToolList>,
    pub settings: RouterSettings,
    cache_responses: AtomicBool,
    redis: RwLock<Option<Arc<RedisCache>>>,
}

impl ProxyRouter {
    // router.search_tools: every reader shares the list the router was built with.
    #[must_use]
    pub fn search_tools(&self) -> Arc<SearchToolList> {
        Arc::clone(&self.search_tools)
    }

    #[must_use]
    pub fn cache_responses(&self) -> bool {
        self.cache_responses.load(Ordering::SeqCst)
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
    pub(crate) fn catalog_snapshot(&self) -> Arc<DeploymentCatalog> {
        let held = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        let snapshot = Arc::clone(&held);
        drop(held);
        snapshot
    }

    // CatalogQueries over the snapshot and the router's live lookup handles.
    #[must_use]
    pub(crate) fn catalog_queries<'router>(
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
    pub(crate) fn model_group_aliases(&self) -> Vec<(String, String)> {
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
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProxyRouter")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}
