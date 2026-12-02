use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;
use betterlite_router::budget_increment::error::{IncrementError, WindowResult};
use betterlite_router::budget_increment::queue::QueuedIncrement;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_increment::window::{WindowCache, WindowRedis as _};
use rust_decimal::Decimal;
use serde_json::Number;
use tokio::sync::Mutex;

use super::redis_tier;

// B3016's window arithmetic over the one spend_counter_cache, so a model budget window shares its keys with B3006 and B3015
pub(crate) struct SpendWindows<Memory: MemoryCacheOps> {
    pub(crate) dual: Arc<DualCache<Memory>>,
    // the read and the write of one increment share this lock, so a concurrent charge cannot lose one
    pub(crate) lock: Mutex<()>,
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
        self.store_number(key, number, ttl).await;
        Ok(())
    }

    async fn reset_spend(&self, key: &str, cost: Decimal, ttl: Duration) -> WindowResult<()> {
        let _write = self.lock.lock().await;
        self.store_spend(key, cost, window_options(ttl)).await;
        Ok(())
    }

    async fn increment_spend(
        &self,
        key: &str,
        cost: Decimal,
        ttl: Duration,
    ) -> WindowResult<Decimal> {
        let _write = self.lock.lock().await;
        let current = match self.dual.async_get_cache(key, true).await {
            None | Some(Json::Null) => Decimal::ZERO,
            Some(Json::Number(number)) => {
                amount_from_text(&number.to_string()).ok_or_else(|| {
                    IncrementError::InvalidCacheValue {
                        key: key.to_owned(),
                    }
                })?
            }
            Some(Json::Text(text)) => {
                amount_from_text(text.trim()).ok_or_else(|| IncrementError::InvalidCacheValue {
                    key: key.to_owned(),
                })?
            }
            Some(Json::Bool(_) | Json::List(_) | Json::Object(_)) => {
                return Err(IncrementError::InvalidCacheValue {
                    key: key.to_owned(),
                });
            }
        };
        let next = current
            .checked_add(cost)
            .ok_or_else(|| IncrementError::SpendOverflow {
                key: key.to_owned(),
            })?;
        self.store_spend(key, next, memory_options(ttl)).await;
        Ok(next)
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
    // Decimal's Display is an exact JSON number, so the text tier holds the spend without a float round trip
    async fn store_spend(&self, key: &str, cost: Decimal, options: CacheOptions) {
        let value = Json::Text(cost.to_string());
        self.dual.async_set_cache(key, &value, options).await;
    }

    async fn store_number(&self, key: &str, number: Number, ttl: Duration) {
        self.dual
            .async_set_cache(key, &Json::Number(number), window_options(ttl))
            .await;
    }
}

fn memory_options(ttl: Duration) -> CacheOptions {
    CacheOptions {
        ttl: Some(ttl.as_secs_f64()),
        local_only: true,
        refresh_ttl: false,
    }
}

fn window_options(ttl: Duration) -> CacheOptions {
    CacheOptions {
        ttl: Some(ttl.as_secs_f64()),
        local_only: false,
        refresh_ttl: false,
    }
}
