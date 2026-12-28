#![cfg(any(test, feature = "testing"))]
#![allow(
    clippy::disallowed_types,
    reason = "the lock events slot starts empty and the server's logging wiring fills it once"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use betterlite_config::sections::anthropic_beta_config::{
    DEFAULT_BETA_HEADERS_URL, Settings as BetaSettings,
};
use betterlite_config::sections::catalog_source::{DEFAULT_MODEL_COST_MAP_URL, Settings};
use betterlite_config::spend_queue::DEFAULT_LOCK_TTL_SECONDS;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::anthropic_beta_config::BetaConfigLoader;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::model_catalog_fetch::{FetchError, HttpFetch};
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::queues::pod_lock::owner::{PodId, PodOwnerError};
use betterlite_db::search_tools::convert::tool::SearchTool;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_service_events::pod_lock::PipelineSlot;
use betterlite_models::source::CatalogStore;
use betterlite_server_inference::router_preview_validation::catalog::{
    AutoRouterCatalog, AutoRouterCatalogEntry,
};
use betterlite_server_management::model_team_assignment::types::ModelEviction;
use betterlite_server_mcp::search_tool_refresh::{RouterSearchRefresh, SearchRefreshError};
use betterlite_server_mcp::search_tool_routes::state::{ConfigSearchTools, PortError, PortFuture};
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use betterlite_server_ops::periodic_reloads::sources::{
    CatalogSourceError, catalog_service, catalog_source,
};
use thiserror::Error;
use uuid::Uuid;

use crate::state::shared::SharedModelSync;

#[derive(Debug, Error)]
pub enum ModelSyncOfflineError {
    #[error("the pod lock owner could not be made")]
    Owner(#[from] PodOwnerError),
    #[error("the offline cost map fetch could not be built")]
    Fetch(#[from] FetchError),
    #[error("the offline cost map source could not be built")]
    Catalog(#[from] CatalogSourceError),
}

// a deployment sync without a database has no rows to read, so adding a deployment returns at once
struct NoDeploymentSync;

impl DeploymentSyncPort for NoDeploymentSync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

struct NoCatalog;

impl AutoRouterCatalog for NoCatalog {
    fn catalog(&self) -> Option<Arc<Vec<AutoRouterCatalogEntry>>> {
        None
    }
}

// no catalog and no router are loaded, so there is nothing to evict
impl ModelEviction for NoCatalog {
    fn remove_catalog_entries(&self, _model_ids: &BTreeSet<String>) {}

    fn delete_deployment(&self, _model_id: &str) {}
}

// an offline proxy has no config file and no router, so it lists no config search tools and its refresh has nothing to reload
impl ConfigSearchTools for NoCatalog {
    fn search_tools(&self) -> PortFuture<'_, Vec<SearchTool>, PortError> {
        Box::pin(ready(Ok(Vec::new())))
    }
}

impl RouterSearchRefresh for NoCatalog {
    fn refresh(&self) -> PortFuture<'_, (), SearchRefreshError> {
        Box::pin(ready(Ok(())))
    }
}

impl SharedModelSync {
    // the group a test builds a ServerState over: no database, no read-through, the executor's cost map and a lock manager without Redis
    pub fn offline(
        client: &ProxiedClient,
        model_cost: &Arc<CatalogStore>,
    ) -> Result<Self, ModelSyncOfflineError> {
        let settings = Settings {
            local: true,
            url: DEFAULT_MODEL_COST_MAP_URL.to_owned(),
        };
        let events = Arc::new(OnceLock::new());
        let spend_lock = PodLockManager::new(
            None,
            DEFAULT_LOCK_TTL_SECONDS,
            Arc::new(PipelineSlot {
                pipeline: Arc::clone(&events),
            }),
            PodId::try_from(Uuid::new_v4())?,
        );
        // like the cost map, the bundled beta headers keep a test off the network
        let beta_settings = BetaSettings {
            local_only: true,
            url: DEFAULT_BETA_HEADERS_URL.to_owned(),
        };
        let beta = BetaConfigLoader::new(client.clone(), beta_settings, ApiLimits::default());
        let cost_map = catalog_service(&settings, Arc::clone(model_cost));
        // the same source type the lifespan builds, over the local cost map, so a reload stays off the network
        let fetch = HttpFetch::new(ProxyTrust::default(), &BTreeMap::new())?;
        let catalog_reload = catalog_source(Arc::clone(&cost_map), Arc::new(fetch))?;
        Ok(Self {
            deployment_sync: Arc::new(NoDeploymentSync),
            auto_router_catalog: Arc::new(NoCatalog),
            eviction: Arc::new(NoCatalog),
            model_read_through: None,
            cost_map,
            beta_headers: Arc::new(beta),
            catalog_reload: Arc::new(catalog_reload),
            reload_config: None,
            spend_lock: Arc::new(spend_lock),
            lock_events: events,
            search_tools: Arc::new(NoCatalog),
            search_refresh: Arc::new(NoCatalog),
        })
    }
}
