use std::sync::Arc;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::alert_settings::types::{AlertType, SlackAlertingArgs};
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::hanging_requests::clock::Clock;

use super::ProxyLogging;
use crate::alerting::runtime::AlertRuntime;

// LiteLLM's InternalUsageCache ping: a Redis-backed usage counter is re-read every second
const USAGE_CACHE_TTL_SECONDS: f64 = 1.0;
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

impl ProxyLogging {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the usage cache through this getter
    pub fn internal_usage_cache(&self) -> Arc<DualCache<LocalMemoryOps>> {
        Arc::clone(&self.core.internal_usage_cache)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - LiteLLM keeps call_details['user_api_key_cache'] readable
    pub fn user_api_key_cache(&self) -> Arc<AuthCache<DualCache<LocalMemoryOps>>> {
        Arc::clone(&self.core.user_api_key_cache)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - LiteLLM keeps the premium-user flag readable
    pub const fn premium_user(&self) -> bool {
        self.core.premium_user
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the SlackAlerting value through this getter
    pub fn slack_alerting(&self) -> Arc<AlertRuntime> {
        Arc::clone(&self.core.slack_alerting)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the alerting destinations through this getter
    pub fn alerting(&self) -> Option<Vec<AlertDestination>> {
        self.core.slack_alerting.snapshot().settings.alerting
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the alert types through this getter
    pub fn alert_types(&self) -> Vec<AlertType> {
        self.core.slack_alerting.snapshot().settings.alert_types
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8656 reads the alerting args through this getter
    pub fn alerting_args(&self) -> SlackAlertingArgs {
        self.core.slack_alerting.snapshot().settings.alerting_args
    }
}

pub(super) fn usage_cache(clock: Clock) -> Result<Arc<DualCache<LocalMemoryOps>>, BackendError> {
    let memory = Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock)?);
    Ok(Arc::new(DualCache::new(
        memory,
        None,
        usage_cache_settings(),
    )))
}

const fn usage_cache_settings() -> DualCacheSettings {
    DualCacheSettings {
        default_in_memory_ttl: Some(USAGE_CACHE_TTL_SECONDS),
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}
