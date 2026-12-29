use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use betterlite_config::sections::Sections;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_policy::error::CooldownPolicyError;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::cooldown_state::record::{KEY_PREFIX, KEY_SUFFIX};
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::router_core::services::{
    CoolingDeploymentsFuture, DEFAULT_MIN_COOLDOWN, RouteServices,
};
use betterlite_router::router_predicates::source_text::source_text;
use betterlite_router::routing_read_batch::local::DEFAULT_MAX_LOCAL_ENTRIES;
use betterlite_router::routing_read_batch::{RequestReads, RoutingReadBatch};
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::RouteKey;

use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};

pub type CatalogView<'a> = (&'a ProxyRouter, &'a DeploymentCatalog, &'a RouterIndexes);

fn catalog_ids((router, view, indexes): CatalogView<'_>, group: Option<&str>) -> Vec<String> {
    let lookup = router.catalog_queries(view, indexes).lookup;
    let values = lookup.get_model_ids(group, false);
    let mut result = Vec::with_capacity(values.len());
    for value in values {
        result.push(if let Json::Text(id) = value {
            id
        } else {
            source_text(&value)
        });
    }
    result
}

// Router.cache's cooldown reads: the cooling deployments, the cooldown list and the minimum cooldown
pub struct CooldownReads {
    pub service: Arc<CooldownPolicyService<RoutingStateStore>>,
}

impl CooldownReads {
    async fn times(&self, all: &[String]) -> Result<BTreeMap<String, f64>, CooldownPolicyError> {
        let service = &self.service;
        let mut order = Cow::Borrowed(all);
        // A preceding backfill could otherwise evict a local hit before we read it.
        if all.chunks(DEFAULT_MAX_LOCAL_ENTRIES).nth(1).is_some() {
            let local = service.local_cooling_ids(all)?;
            if !local.is_empty() {
                order.to_mut().sort_by_key(|id| !local.contains(id));
            }
        }
        let mut durations = BTreeMap::new();
        let (mut batch, mut request) = (RoutingReadBatch::default(), RequestReads::default());
        // Correct each batch's local expiries before the next backfill can evict a tied key.
        for chunk in order.chunks(DEFAULT_MAX_LOCAL_ENTRIES) {
            let read = service.cooldown_debug_info(&mut batch, &mut request, chunk);
            for entry in read.await? {
                durations.insert(entry.model_id, entry.record.cooldown_time);
            }
        }
        Ok(durations)
    }

    pub async fn exhausted(
        reads: Option<Self>,
        catalog: CatalogView<'_>,
        group: &str,
        sections: &Sections,
    ) -> NoDeployment {
        let mut all = catalog_ids(catalog, None);
        let named = catalog_ids(catalog, Some(group));
        let mut durations = BTreeMap::new();
        if let Some(reader) = reads {
            all.retain(|id| {
                RouteKey::parse(&format!("{KEY_PREFIX}{id}{KEY_SUFFIX}"))
                    .inspect_err(|error| tracing::warn!(%error, "skipping oversized cooldown key"))
                    .is_ok()
            });
            match reader.times(&all).await {
                Ok(times) => durations = times,
                Err(error) => tracing::warn!(%error, "cooldown read failed"),
            }
        }
        all.retain(|id| durations.contains_key(id));
        let minimum = named
            .iter()
            .filter_map(|id| durations.get(id).copied())
            .reduce(f64::min);
        NoDeployment::new(
            group.to_owned(),
            minimum.unwrap_or(sections.cooldown_decisions.cooldown_time),
            sections.static_eligibility.enable_pre_call_checks,
            all,
            named,
        )
    }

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
