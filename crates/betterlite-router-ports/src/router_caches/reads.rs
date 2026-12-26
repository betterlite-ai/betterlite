use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::services::{
    CoolingDeploymentsFuture, DEFAULT_MIN_COOLDOWN, RouteServices,
};
use betterlite_router::routing_read_batch::{RequestReads, RoutingReadBatch};
use betterlite_router::routing_state_store::RoutingStateStore;

use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};

// Router.cache's cooldown reads: the cooling deployments, the cooldown list and the minimum cooldown
pub struct CooldownReads {
    pub service: Arc<CooldownPolicyService<RoutingStateStore>>,
}

impl CooldownReads {
    // _async_get_cooldown_deployments: the deployments among the candidates that are cooling, read over a fresh batch
    #[must_use]
    pub fn cooling<'read>(
        &'read self,
        model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        let service = &self.service;
        Box::pin(async move {
            let mut batch = RoutingReadBatch::default();
            let mut request = RequestReads::default();
            match service
                .cooling_deployment_ids(&mut batch, &mut request, model_ids)
                .await
            {
                Ok(ids) => ids,
                Err(error) => {
                    tracing::warn!(%error, "the cooldown read failed, so no deployment is filtered");
                    Vec::new()
                }
            }
        })
    }

    // _get_cooldown_deployments: the memory tier's cooling deployments over every model id the router knows
    #[must_use]
    pub fn cooldown_list(&self, router: &ProxyRouter) -> Vec<String> {
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        let model_ids: Vec<String> = queries
            .lookup
            .get_model_ids(None, false)
            .into_iter()
            .filter_map(|value| match value {
                Json::Text(model_id) => Some(model_id),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect();
        match self.service.local_cooling_ids(&model_ids) {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(%error, "the local cooldown list failed");
                Vec::new()
            }
        }
    }

    // cooldown_cache.get_min_cooldown: the shortest configured cooldown among the ids, or the router default
    #[must_use]
    pub fn min_cooldown(&self, model_ids: &[String]) -> f64 {
        match self.service.local_min_cooldown(model_ids) {
            Ok(minimum) => minimum,
            Err(error) => {
                tracing::warn!(%error, "the local minimum cooldown failed");
                DEFAULT_MIN_COOLDOWN
            }
        }
    }
}

// A router with no optional pre-call checks: the cooldown reads, the router source and the scheduler queue
pub struct CacheServices {
    pub cooldowns: CooldownReads,
    pub source: Arc<dyn RouterSource>,
    pub scheduler: Arc<RequestScheduler>,
}

impl RouteServices for CacheServices {
    fn min_cooldown(&self, model_ids: &[String]) -> f64 {
        self.cooldowns.min_cooldown(model_ids)
    }

    fn cooldown_list(&self) -> Vec<String> {
        match self.source.current() {
            Ok(router) => self.cooldowns.cooldown_list(&router),
            Err(NoRouter) => Vec::new(),
        }
    }

    fn cooling_deployments<'read>(
        &'read self,
        model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        self.cooldowns.cooling(model_ids)
    }

    fn request_scheduler(&self) -> Option<&RequestScheduler> {
        Some(self.scheduler.as_ref())
    }
}
