use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::batch_reads::{BatchReadOptions, BatchReads as _};
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;
use betterlite_rate_limit::legacy_completion_accounting::counter_cache::CounterCache;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::{
    LegacyCacheValue, LegacyUsageCache, MinuteCounter, UsageCacheError,
};
use indexmap::IndexMap;
use num_traits::ToPrimitive as _;
use serde_json::Number;

use super::events::whole_i64;

pub struct LegacyDualCache {
    pub(super) cache: Arc<DualCache<LocalMemoryOps>>,
}

#[async_trait]
impl LegacyUsageCache for LegacyDualCache {
    async fn batch_get(
        &self,
        keys: &[Option<String>],
        _parent_otel_span: Option<&ParentOtelSpan>,
    ) -> Result<Option<Vec<Option<LegacyCacheValue>>>, UsageCacheError> {
        let mut requested = Vec::new();
        let mut slots = Vec::new();
        for (index, entry) in keys.iter().enumerate() {
            if let Some(key) = entry {
                requested.push(key.clone());
                slots.push(index);
            }
        }
        let mut answers = vec![None; keys.len()];
        if requested.is_empty() {
            return Ok(Some(answers));
        }
        let fetched = self
            .cache
            .async_batch_get_cache(&requested, batch_options(false))
            .await;
        let Some(stored) = fetched else {
            return Ok(None);
        };
        if stored.len() != requested.len() {
            return Ok(None);
        }
        for (slot_index, stored_item) in slots.into_iter().zip(stored) {
            if let Some(target) = answers.get_mut(slot_index) {
                *target = stored_item.as_ref().and_then(value_from_json);
            }
        }
        Ok(Some(answers))
    }

    async fn batch_set(
        &self,
        entries: &[(String, LegacyCacheValue)],
        ttl: u64,
        _parent_otel_span: Option<&ParentOtelSpan>,
        local_only: bool,
    ) -> Result<(), UsageCacheError> {
        let encoded: Vec<(String, Json)> = entries
            .iter()
            .map(|(key, value)| (key.clone(), value_to_json(value)))
            .collect();
        let options = write_options(ttl.to_f64(), local_only);
        self.cache.async_set_cache_pipeline(&encoded, options).await;
        Ok(())
    }
}

#[async_trait]
impl CounterCache for LegacyDualCache {
    async fn get(
        &self,
        key: &str,
        _parent_otel_span: Option<&ParentOtelSpan>,
        local_only: bool,
    ) -> Result<Option<LegacyCacheValue>, UsageCacheError> {
        let fetched = self.cache.async_get_cache(key, local_only).await;
        let Some(stored) = fetched else {
            return Ok(None);
        };
        Ok(value_from_json(&stored))
    }

    async fn set(
        &self,
        key: &str,
        value: LegacyCacheValue,
        ttl: u64,
        parent_otel_span: Option<&ParentOtelSpan>,
    ) -> Result<(), UsageCacheError> {
        LegacyUsageCache::batch_set(
            self,
            &[(key.to_owned(), value)],
            ttl,
            parent_otel_span,
            false,
        )
        .await
    }

    async fn increment(
        &self,
        key: &str,
        delta: i64,
        _parent_otel_span: Option<&ParentOtelSpan>,
        local_only: bool,
    ) -> Result<(), UsageCacheError> {
        count_delta(self.cache.as_ref(), key, delta, local_only).await;
        Ok(())
    }
}

async fn count_delta(cache: &DualCache<LocalMemoryOps>, key: &str, delta: i64, local_only: bool) {
    let amount = delta.to_f64().unwrap_or_default();
    let options = write_options(None, local_only);
    let _counted = cache.async_increment_cache(key, amount, options).await;
}

const fn write_options(ttl: Option<f64>, local_only: bool) -> CacheOptions {
    CacheOptions {
        ttl,
        local_only,
        refresh_ttl: false,
    }
}

const fn batch_options(local_only: bool) -> BatchReadOptions {
    BatchReadOptions {
        local_only,
        throttle_redis: true,
    }
}

pub(super) fn value_to_json(value: &LegacyCacheValue) -> Json {
    match value {
        LegacyCacheValue::Count(count) => Json::Number(Number::from(*count)),
        LegacyCacheValue::Counter(counter) => Json::Object(IndexMap::from([
            (
                String::from("current_requests"),
                Json::Number(Number::from(counter.current_requests)),
            ),
            (
                String::from("current_tpm"),
                Json::Number(Number::from(counter.current_tpm)),
            ),
            (
                String::from("current_rpm"),
                Json::Number(Number::from(counter.current_rpm)),
            ),
        ])),
    }
}

pub(super) fn value_from_json(value: &Json) -> Option<LegacyCacheValue> {
    match value {
        Json::Number(number) => whole_i64(number).map(LegacyCacheValue::Count),
        Json::Object(fields) => counter_from_fields(fields).map(LegacyCacheValue::Counter),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) => None,
    }
}

fn counter_from_fields(fields: &IndexMap<String, Json>) -> Option<MinuteCounter> {
    Some(MinuteCounter {
        current_requests: counter_field(fields, "current_requests")?,
        current_tpm: counter_field(fields, "current_tpm")?,
        current_rpm: counter_field(fields, "current_rpm")?,
    })
}

fn counter_field(fields: &IndexMap<String, Json>, name: &str) -> Option<i64> {
    match fields.get(name) {
        Some(Json::Number(number)) => whole_i64(number),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
