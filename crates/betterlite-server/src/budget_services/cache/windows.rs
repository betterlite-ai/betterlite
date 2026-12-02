use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;
use betterlite_router::budget_increment::error::{IncrementError, WindowResult};
use betterlite_router::budget_increment::queue::QueuedIncrement;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_increment::window::{WindowCache, WindowRedis as _};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive as _, ToPrimitive as _};
use serde_json::Number;

use super::redis_tier;

// B3016's window arithmetic over the one spend_counter_cache, so a model budget window shares its keys with B3006 and B3015
pub(crate) struct SpendWindows<Memory: MemoryCacheOps> {
    pub(crate) dual: Arc<DualCache<Memory>>,
}

#[async_trait]
impl<Memory: MemoryCacheOps> WindowCache for SpendWindows<Memory> {
    async fn read_start_time(&self, key: &str) -> WindowResult<Option<f64>> {
        match self.dual.async_get_cache(key, false).await {
            None | Some(Json::Null) => Ok(None),
            Some(Json::Number(number)) => {
                number
                    .as_f64()
                    .map(Some)
                    .ok_or_else(|| IncrementError::InvalidCacheValue {
                        key: key.to_owned(),
                    })
            }
            Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
                Err(IncrementError::InvalidCacheValue {
                    key: key.to_owned(),
                })
            }
        }
    }

    async fn write_start_time(
        &self,
        key: &str,
        start_time: f64,
        ttl: Duration,
    ) -> WindowResult<()> {
        let number = Number::from_f64(start_time).ok_or(IncrementError::InvalidSeconds {
            seconds: start_time,
        })?;
        self.store_number(key, number, ttl).await
    }

    async fn reset_spend(&self, key: &str, cost: Decimal, ttl: Duration) -> WindowResult<()> {
        let number = spend_number(key, cost)?;
        self.store_number(key, number, ttl).await
    }

    async fn increment_spend(
        &self,
        key: &str,
        cost: Decimal,
        ttl: Duration,
    ) -> WindowResult<Decimal> {
        let amount = spend_amount(key, cost)?;
        let counted = self
            .dual
            .in_memory_cache
            .increment_cache(key, amount, Some(ttl.as_secs_f64()))
            .map_err(|source| window_error(key, source))?;
        Decimal::from_f64(counted).ok_or_else(|| IncrementError::SpendOverflow {
            key: key.to_owned(),
        })
    }

    async fn write_increments(&self, operations: &[QueuedIncrement]) -> bool {
        let Some(redis) = redis_tier(self.dual.as_ref()) else {
            return true;
        };
        RedisCacheWindow { cache: redis }
            .write_increments(operations)
            .await
    }
}

impl<Memory: MemoryCacheOps> SpendWindows<Memory> {
    async fn store_number(&self, key: &str, number: Number, ttl: Duration) -> WindowResult<()> {
        self.dual
            .async_set_cache(key, &Json::Number(number), window_options(ttl))
            .await;
        Ok(())
    }
}

fn spend_amount(key: &str, cost: Decimal) -> WindowResult<f64> {
    cost.to_f64().ok_or_else(|| IncrementError::SpendOverflow {
        key: key.to_owned(),
    })
}

fn spend_number(key: &str, cost: Decimal) -> WindowResult<Number> {
    Number::from_f64(spend_amount(key, cost)?).ok_or_else(|| IncrementError::SpendOverflow {
        key: key.to_owned(),
    })
}

fn window_options(ttl: Duration) -> CacheOptions {
    CacheOptions {
        ttl: Some(ttl.as_secs_f64()),
        local_only: false,
        refresh_ttl: false,
    }
}

fn window_error(key: &str, source: BackendError) -> IncrementError {
    match source {
        BackendError::Cache { source } => IncrementError::Cache { source },
        BackendError::IncrementOutOfRange { .. } => IncrementError::SpendOverflow {
            key: key.to_owned(),
        },
        BackendError::Unsupported(_)
        | BackendError::NotNumeric { .. }
        | BackendError::InvalidDefaultDuration { .. }
        | BackendError::InvalidDefaultSeconds { .. } => IncrementError::InvalidCacheValue {
            key: key.to_owned(),
        },
    }
}
