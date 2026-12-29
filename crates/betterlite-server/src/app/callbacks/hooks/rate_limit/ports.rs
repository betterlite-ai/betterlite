use std::convert::Infallible;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_rate_limit::dynamic_admission::hook::{ModelGroupInfoError, ModelGroupInfoSource};
use betterlite_rate_limit::dynamic_limits::ports::{
    CacheReadError, CacheWriteError, DynamicLimitRouter, MinuteSetCache, RouterReadError,
};
use betterlite_rate_limit::dynamic_priority::cache::SaturationCache;
use betterlite_rate_limit::limiter_records::CacheCounterValue;
use betterlite_rate_limit::provider_attribution::ModelGroupLimits;
use betterlite_rate_limit::rate_limit_window_store::CounterCache;
use betterlite_router::deployment_model_info::deployment_info::get_model_info;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_usage::counters::{BatchCounters, UsageCounterCache};
use betterlite_router::model_group_usage::usage::{UsageSeries, group_counter_totals};
use num_traits::ToPrimitive as _;
use serde_json::Number;

use crate::app::callbacks::catalog::prometheus::router::LiveRouterPorts;
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::source;

// the legacy handler's DualCache set: async_set_cache_sadd keeps the members as one list, which a read gives back
#[async_trait]
impl MinuteSetCache for UsageCachePorts {
    async fn async_get_cache(&self, key: &str) -> Result<Option<Vec<String>>, CacheReadError> {
        let Some(stored) = self.cache.async_get_cache(key, false).await else {
            return Ok(None);
        };
        let Json::List(members) = stored else {
            return Err(CacheReadError);
        };
        let mut names = Vec::with_capacity(members.len());
        for member in members {
            match member {
                Json::Text(name) => names.push(name),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    return Err(CacheReadError);
                }
            }
        }
        Ok(Some(names))
    }

    async fn async_set_cache_sadd(
        &self,
        key: &str,
        values: &[String],
        ttl: i64,
    ) -> Result<(), CacheWriteError> {
        let options = CacheOptions {
            ttl: ttl.to_f64(),
            local_only: false,
            refresh_ttl: false,
        };
        let added = self.cache.async_set_cache_sadd(key, values, options);
        added.await.map_err(|error| {
            tracing::debug!(%error, "the minute set add failed");
            CacheWriteError
        })
    }
}

// the v3 handler's saturation read through the same usage cache the v3 limiter counts in
#[async_trait]
impl SaturationCache for UsageCachePorts {
    // DualCache has no read that backfills memory with a caller's ttl, so a Redis hit keeps the default memory ttl
    async fn get_cache(
        &self,
        key: &str,
        local_only: bool,
        _local_ttl: i64,
    ) -> Option<CacheCounterValue> {
        CounterCache::get_cache(self, key, local_only).await
    }
}

// Router.get_model_group_info, get_model_group_usage and get_model_info over the router installed at each call
#[async_trait]
impl DynamicLimitRouter for LiveRouterPorts {
    async fn get_model_group_info(
        &self,
        model_group: &str,
    ) -> Result<Option<ModelGroupLimits>, RouterReadError> {
        // model_group_info already logged why the router read failed
        let read = self.model_group_info(model_group);
        read.map_err(|_unreadable| RouterReadError::GroupInfo)
    }

    async fn get_model_group_usage(
        &self,
        model_group: &str,
    ) -> Result<(Option<i64>, Option<i64>), RouterReadError> {
        let view = self.views.current().ok_or(RouterReadError::GroupUsage)?;
        let snapshot = view.router.catalog_snapshot();
        let model_list = view
            .router
            .catalog_queries(&snapshot, &view.router.indexes_snapshot())
            .lookup
            .get_model_list(Some(model_group), None)
            .map_err(|error| {
                tracing::debug!(%error, "the model list read failed");
                RouterReadError::GroupUsage
            })?;
        let counters = UsageCounters {
            cache: self.counters.as_ref(),
        };
        let deployments = Some(model_list.as_slice());
        let now = SystemTime::now();
        group_counter_totals(UsageSeries::Standard, deployments, &counters, now)
            .await
            .map_err(|error| {
                tracing::debug!(%error, "the model group usage read failed");
                RouterReadError::GroupUsage
            })
    }

    fn get_model_info(&self, id: &str) -> Option<String> {
        let view = self.views.current()?;
        let snapshot = view.router.catalog_snapshot();
        let catalog = CatalogSnapshot { catalog: &snapshot };
        let deployment = get_model_info(&catalog, id).ok().flatten()?;
        Some(deployment.model_name.clone())
    }
}

struct UsageCounters<'cache> {
    cache: &'cache DualCache<LocalMemoryOps>,
}

#[async_trait]
impl UsageCounterCache for UsageCounters<'_> {
    type Error = Infallible;

    async fn batch_get(&self, keys: &[String]) -> Result<Option<Vec<Option<Json>>>, Infallible> {
        let reader = BatchCounters { cache: self.cache };
        let Some(mut values) = reader.batch_get(keys).await? else {
            return Ok(None);
        };
        // DualCache stores its increments as floats, but the router totals sum integer counters.
        for value in values.iter_mut().flatten() {
            if let Json::Number(number) = value
                && number.is_f64()
                && let Some(amount) = number.as_f64()
                && amount.fract() == 0.0_f64
                && let Some(whole) = amount.to_i64()
            {
                *number = Number::from(whole);
            }
        }
        Ok(Some(values))
    }
}

// the v3 handler reads the group before its try block, so no installed router is the error LiteLLM raises
impl ModelGroupInfoSource for LiveRouterPorts {
    fn model_group_info(
        &self,
        model: &str,
    ) -> Result<Option<ModelGroupLimits>, ModelGroupInfoError> {
        let Some(view) = self.views.current() else {
            return Err(ModelGroupInfoError::NoRouter {
                model: model.to_owned(),
            });
        };
        group_limits(&view.router, model).map_err(|error| {
            tracing::debug!(%error, "the router's model group info read failed");
            ModelGroupInfoError::Unavailable {
                model: model.to_owned(),
            }
        })
    }
}

fn group_limits(
    router: &Arc<ProxyRouter>,
    model_group: &str,
) -> Result<Option<ModelGroupLimits>, GroupInfoError<ResolutionError>> {
    let info = source::model_group_info(router, model_group)?;
    Ok(info.map(|group| ModelGroupLimits {
        rpm: group.rpm,
        tpm: group.tpm,
    }))
}
