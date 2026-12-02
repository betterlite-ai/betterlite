use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_models::decisions::Json;
use betterlite_router::budget_increment::error::{IncrementError, WindowResult};
use betterlite_router::budget_increment::queue::QueuedIncrement;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::budget_increment::window::{WindowCache, WindowRedis as _};
use rust_decimal::Decimal;
use serde_json::Number;

use super::redis_tier;

// B3016's window arithmetic over the one spend_counter_cache, so a model budget window shares its keys with B3006 and B3015
pub(crate) struct SpendWindows<Memory: MemoryCacheOps> {
    pub(crate) dual: Arc<DualCache<Memory>>,
    // one charge's memory read and write share this lock, and the redis write happens after the guard drops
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
        {
            // the tier projects stored text through JSON, so the exact decimal goes in as a JSON string and reads back as text
            let _write = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
            let _stored = self.dual.in_memory_cache.set_cache(
                key,
                CacheValue::Text(format!("\"{cost}\"")),
                Some(ttl.as_secs_f64()),
            );
        }
        let Some(redis) = redis_tier(self.dual.as_ref()) else {
            return Ok(());
        };
        // redis takes the bare number its INCRBYFLOAT reads, as LiteLLM's reset does
        RedisCacheWindow { cache: redis }
            .write_spend(key, cost, ttl)
            .await;
        Ok(())
    }

    async fn increment_spend(
        &self,
        key: &str,
        cost: Decimal,
        ttl: Duration,
    ) -> WindowResult<Decimal> {
        let _write = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let current = match self.dual.in_memory_cache.get_cache(key).ok().flatten() {
            None | Some(CacheValue::Null) => Some(Decimal::ZERO),
            Some(CacheValue::Integer(whole)) => amount_from_text(&whole.to_string()),
            Some(CacheValue::Float(float)) => amount_from_text(&float.to_string()),
            Some(CacheValue::Text(text)) => amount_from_text(text.trim()),
            Some(
                CacheValue::Credential(_)
                | CacheValue::Bytes(_)
                | CacheValue::Boolean(_)
                | CacheValue::Array(_)
                | CacheValue::Object(_),
            ) => None,
        }
        .ok_or_else(|| IncrementError::InvalidCacheValue {
            key: key.to_owned(),
        })?;
        let next = current
            .checked_add(cost)
            .ok_or_else(|| IncrementError::SpendOverflow {
                key: key.to_owned(),
            })?;
        // a JSON string keeps the decimal exact: the tier hands stored text back as text, where bare digits decode to its number marker
        let _stored = self.dual.in_memory_cache.set_cache(
            key,
            CacheValue::Text(format!("\"{next}\"")),
            Some(ttl.as_secs_f64()),
        );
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
    async fn store_number(&self, key: &str, number: Number, ttl: Duration) {
        self.dual
            .async_set_cache(
                key,
                &Json::Number(number),
                CacheOptions {
                    ttl: Some(ttl.as_secs_f64()),
                    local_only: false,
                    refresh_ttl: false,
                },
            )
            .await;
    }
}
