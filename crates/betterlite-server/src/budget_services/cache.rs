pub(crate) mod values;
pub(crate) mod windows;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::model_budget_limiter::cache::ModelBudgetCache;
use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::budget_increment::error::IncrementError;
use betterlite_router::budget_increment::increment::BudgetIncrement;
use betterlite_router::budget_increment::queue::IncrementQueue;
use betterlite_router::budget_increment::window::BudgetConfig;
use betterlite_router::routing_value_store::Clock;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive as _;
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use self::values::{spend_from_cached_value, spend_from_json};
use self::windows::SpendWindows;

#[derive(Debug, Error)]
pub(crate) enum SpendCacheError {
    #[error(transparent)]
    Window(#[from] IncrementError),
}

// _PROXY_VirtualKeyModelMaxBudgetLimiter's cache: spend_counter_cache reached the way LiteLLM's dual cache reads it
pub(crate) struct BudgetCache<Memory: MemoryCacheOps + 'static> {
    dual: Arc<DualCache<Memory>>,
    windows: BudgetIncrement<SpendWindows<Memory>>,
    tasks: TaskTracker,
}

impl<Memory: MemoryCacheOps + 'static> BudgetCache<Memory> {
    pub(crate) fn new(
        dual: Arc<DualCache<Memory>>,
        spend_clock: Clock,
        tasks: TaskTracker,
    ) -> Self {
        let windows = BudgetIncrement {
            cache: Arc::new(SpendWindows {
                dual: Arc::clone(&dual),
                lock: Mutex::new(()),
            }),
            clock: spend_clock,
            queue: Arc::new(Mutex::new(IncrementQueue::default())),
            flush_lock: Arc::new(AsyncMutex::new(())),
        };
        Self {
            dual,
            windows,
            tasks,
        }
    }
}

impl<Memory: MemoryCacheOps + 'static> ModelBudgetCache for BudgetCache<Memory> {
    type Error = SpendCacheError;

    fn redis_configured(&self) -> bool {
        redis_tier(self.dual.as_ref()).is_some()
    }

    async fn redis_spend(&self, key: &str) -> Option<CachedSpend> {
        let redis = redis_tier(self.dual.as_ref())?;
        let stored = redis.async_get_cache(key).await.ok()??;
        spend_from_cached_value(stored)
    }

    async fn memory_spend(&self, key: &str) -> Option<CachedSpend> {
        let stored = self.dual.async_get_cache(key, true).await?;
        spend_from_json(&stored)
    }

    async fn increment_counter(&self, key: &str, ttl: Duration) -> Option<Decimal> {
        let options = CacheOptions {
            ttl: Some(ttl.as_secs_f64()),
            local_only: false,
            refresh_ttl: true,
        };
        let counted = self
            .dual
            .async_increment_cache(key, 1.0_f64, options)
            .await?;
        Decimal::from_f64(counted)
    }

    async fn increment_spend(
        &self,
        duration: Duration,
        spend_key: &str,
        start_time_key: &str,
        cost: Decimal,
    ) -> Result<(), SpendCacheError> {
        let budget = BudgetConfig {
            max_budget: None,
            budget_duration: Some(duration),
        };
        self.windows
            .increment_spend_for_key(&budget, spend_key, start_time_key, cost)
            .await
            .map_err(SpendCacheError::from)
    }

    async fn flush_increments(&self) {
        let _flushed = self.windows.flush_increments(&self.tasks).await;
    }
}

pub(crate) fn redis_tier<Memory>(cache: &DualCache<Memory>) -> Option<Arc<RedisCache>>
where
    Memory: MemoryCacheOps,
{
    match cache.redis_cache.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}
