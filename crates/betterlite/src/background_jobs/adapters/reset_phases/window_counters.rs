use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::team_window_reset::cache::{
    CounterReadFuture, CounterWriteFuture, WindowCounterCache,
};
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;

use crate::background_jobs::adapters::reset_caches::ResetCaches;

#[derive(Debug, thiserror::Error)]
pub enum WindowCounterError {
    #[error("the window spend counter {0} does not fit a float cache value")]
    OutOfRange(Decimal),
    #[error("the window spend counter could not be written to Redis")]
    Redis(#[source] RedisCacheValuesError),
}

fn counter_amount(value: Decimal) -> Result<f64, WindowCounterError> {
    let Some(amount) = value.to_f64() else {
        return Err(WindowCounterError::OutOfRange(value));
    };
    Ok(amount)
}

fn counter_from_json(value: &Json) -> Option<Decimal> {
    match value {
        Json::Number(number) => amount_from_text(&number.to_string()),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

impl WindowCounterCache for ResetCaches {
    type Failure = WindowCounterError;

    fn set_memory(&self, key: &str, value: Decimal) {
        let amount = match counter_amount(value) {
            Ok(amount) => amount,
            Err(error) => {
                tracing::warn!(key, %error, "the window spend counter was not stored in memory");
                return;
            }
        };
        if let Err(error) =
            self.spend_counters
                .in_memory_cache
                .set_cache(key, CacheValue::Float(amount), None)
        {
            tracing::warn!(
                key,
                %error,
                "the window spend counter could not be stored in memory"
            );
        }
    }

    fn set_redis<'cache>(
        &'cache self,
        key: &'cache str,
        value: Decimal,
    ) -> CounterWriteFuture<'cache, Self::Failure> {
        Box::pin(async move {
            let held = match self.spend_counters.redis_cache.read() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            };
            let Some(redis) = held else {
                return Ok(());
            };
            let amount = counter_amount(value)?;
            let _stored = redis
                .values
                .async_set_cache(Some(key), &amount, None, false)
                .await
                .map_err(WindowCounterError::Redis)?;
            Ok(())
        })
    }

    fn read<'cache>(&'cache self, key: &'cache str) -> CounterReadFuture<'cache, Self::Failure> {
        Box::pin(async move {
            let cached = self.spend_counters.async_get_cache(key, false).await;
            Ok(cached.as_ref().and_then(counter_from_json))
        })
    }
}
