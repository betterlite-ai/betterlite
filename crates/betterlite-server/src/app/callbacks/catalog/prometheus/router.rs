use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_logging::prometheus::failure::RequestedModelCatalog;
use betterlite_logging::prometheus_rate_limits::{RemainingModelGroupUsage, RemainingUsageError};
use betterlite_models::resolution::ResolutionError;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_usage::counters::BatchCounters;
use betterlite_router::model_group_usage::metadata::GroupMetadata;
use betterlite_router::model_group_usage::remaining::group_remaining_usage;

use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::source;
use crate::router_views::RouterViews;

// litellm.proxy.proxy_server.llm_router as PrometheusLogger reads it: the router installed at the time of each call
pub struct LiveRouterPorts {
    pub views: Arc<RouterViews>,
    // the counters Router.cache holds; the router reads its usage keys from here
    pub counters: Arc<DualCache<LocalMemoryOps>>,
}

// Router._cached_get_model_group_info over the installed router
struct GroupInfo<'router> {
    router: &'router Arc<ProxyRouter>,
}

#[async_trait]
impl GroupMetadata for GroupInfo<'_> {
    type Error = GroupInfoError<ResolutionError>;

    async fn cached_group_info(
        &self,
        model_group: &str,
    ) -> Result<Option<ModelGroupInfo>, Self::Error> {
        source::model_group_info(self.router, model_group)
    }
}

// with no router installed LiteLLM's llm_router is None, so nothing is recognized
impl RequestedModelCatalog for LiveRouterPorts {
    fn is_recognized_model(&self, model: &str) -> bool {
        self.views
            .current()
            .is_some_and(|view| view.is_recognized_model(model))
    }

    fn is_team_public_model(&self, model: &str) -> bool {
        self.views
            .current()
            .is_some_and(|view| view.is_team_public_model(model))
    }

    fn matches_pattern_route(&self, model: &str) -> bool {
        self.views
            .current()
            .is_some_and(|view| view.matches_pattern_route(model))
    }
}

#[async_trait]
impl RemainingModelGroupUsage for LiveRouterPorts {
    // ast-grep-ignore: no-long-names
    async fn get_remaining_model_group_usage(
        &self,
        model_group: &str,
    ) -> Result<BTreeMap<String, i64>, RemainingUsageError> {
        let Some(view) = self.views.current() else {
            return Ok(BTreeMap::new());
        };
        let snapshot = view.router.catalog_snapshot();
        let indexes = view.router.indexes_snapshot();
        let model_list = view
            .router
            .catalog_queries(&snapshot, &indexes)
            .lookup
            .get_model_list(Some(model_group), None)
            .map_err(|error| {
                tracing::debug!(%error, "the model list read failed");
                RemainingUsageError::Unavailable
            })?;
        let metadata = GroupInfo {
            router: &view.router,
        };
        let counters = BatchCounters {
            cache: self.counters.as_ref(),
        };
        let now = SystemTime::now();
        group_remaining_usage(
            model_group,
            Some(model_list.as_slice()),
            &metadata,
            &counters,
            now,
        )
        .await
        .map(|usage| usage.into_iter().collect())
        .map_err(|error| {
            tracing::debug!(%error, "the model group usage read failed");
            RemainingUsageError::Unavailable
        })
    }
}
