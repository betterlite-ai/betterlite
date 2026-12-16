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
        let mut present = Vec::new();
        let mut positions = Vec::new();
        for (index, entry) in keys.iter().enumerate() {
            if let Some(key) = entry {
                present.push(key.clone());
                positions.push(index);
            }
        }
        let mut values = vec![None; keys.len()];
        if present.is_empty() {
            return Ok(Some(values));
        }
        let fetched = self
            .cache
            .async_batch_get_cache(&present, batch_options(false))
            .await;
        let Some(stored) = fetched else {
            return Ok(None);
        };
        if stored.len() != present.len() {
            return Ok(None);
        }
        for (position, value) in positions.into_iter().zip(stored) {
            if let Some(slot) = values.get_mut(position) {
                *slot = value.as_ref().and_then(value_from_json);
            }
        }
        Ok(Some(values))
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
        let options = CacheOptions {
            ttl: ttl.to_f64(),
            local_only,
            refresh_ttl: false,
        };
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
        Ok(self
            .cache
            .async_get_cache(key, local_only)
            .await
            .as_ref()
            .and_then(value_from_json))
    }

    async fn set(
        &self,
        key: &str,
        value: LegacyCacheValue,
        ttl: u64,
        _parent_otel_span: Option<&ParentOtelSpan>,
    ) -> Result<(), UsageCacheError> {
        let encoded = value_to_json(&value);
        let options = CacheOptions {
            ttl: ttl.to_f64(),
            local_only: false,
            refresh_ttl: false,
        };
        self.cache.async_set_cache(key, &encoded, options).await;
        Ok(())
    }

    async fn increment(
        &self,
        key: &str,
        delta: i64,
        _parent_otel_span: Option<&ParentOtelSpan>,
        local_only: bool,
    ) -> Result<(), UsageCacheError> {
        let options = CacheOptions {
            ttl: None,
            local_only,
            refresh_ttl: false,
        };
        let _counted = self
            .cache
            .async_increment_cache(key, delta.to_f64().unwrap_or_default(), options)
            .await;
        Ok(())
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
