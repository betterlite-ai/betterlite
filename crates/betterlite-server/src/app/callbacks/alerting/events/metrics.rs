use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::batch_reads::{BatchReadOptions, BatchReads as _};
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;

use crate::alerting::deployment_reports::deployment_metrics::DailyReportCache;

// LiteLLM passes no ttl to these calls, so the usage cache's one second default applies
const CACHE_DEFAULTS: CacheOptions = CacheOptions {
    ttl: None,
    local_only: false,
    refresh_ttl: false,
};

// LiteLLM logs a failed metric write from the success event as an error and from the failure event at debug
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoggedEvent {
    Success,
    Failure,
}

// async_update_daily_reports and the daily report over ProxyLogging's internal usage DualCache.
pub struct DailyMetricsCache {
    pub cache: Arc<DualCache<LocalMemoryOps>>,
    pub event: LoggedEvent,
}

#[async_trait]
impl DailyReportCache for DailyMetricsCache {
    async fn get(&self, key: &str) -> Option<Json> {
        self.cache.async_get_cache(key, false).await
    }

    async fn set(&self, key: &str, value: &Json) {
        self.cache.async_set_cache(key, value, CACHE_DEFAULTS).await;
    }

    // the DualCache already logged why the increment failed; this adds the line SlackAlerting writes around it
    async fn increment(&self, key: &str, amount: f64) {
        if self
            .cache
            .async_increment_cache(key, amount, CACHE_DEFAULTS)
            .await
            .is_some()
        {
            return;
        }
        match self.event {
            LoggedEvent::Success => tracing::error!(
                "[Non-Blocking Error] Slack Alerting: Got error in logging LLM deployment latency: the usage cache could not increment {key}"
            ),
            LoggedEvent::Failure => {
                tracing::debug!("Exception raises -the usage cache could not increment {key}");
            }
        }
    }

    async fn batch_get(&self, keys: &[String]) -> Option<Vec<Option<Json>>> {
        let options = BatchReadOptions {
            local_only: false,
            throttle_redis: true,
        };
        self.cache.async_batch_get_cache(keys, options).await
    }

    async fn set_many(&self, entries: &[(String, Json)]) {
        self.cache
            .async_set_cache_pipeline(entries, CACHE_DEFAULTS)
            .await;
    }
}
