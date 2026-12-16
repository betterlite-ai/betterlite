use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::batch_reads::{BatchReadOptions, BatchReads as _};
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_models::decisions::Json;
use betterlite_rate_limit::legacy_completion_accounting::counter_cache::CounterCache;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::{
    LegacyCacheValue, LegacyUsageCache, UsageCacheError,
};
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
            .async_batch_get_cache(
                &requested,
                BatchReadOptions {
                    local_only: false,
                    throttle_redis: true,
                },
            )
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
    let options = CacheOptions {
        ttl: None,
        local_only,
        refresh_ttl: false,
    };
    let _counted = cache.async_increment_cache(key, amount, options).await;
}

pub(super) fn value_to_json(value: &LegacyCacheValue) -> Json {
    let Ok(encoded) = serde_json::to_value(value) else {
        return Json::Null;
    };
    serde_json::from_value::<Json>(encoded).unwrap_or(Json::Null)
}

pub(super) fn value_from_json(value: &Json) -> Option<LegacyCacheValue> {
    let normalized = normalized_whole_numbers(value);
    let encoded = serde_json::to_value(normalized).ok()?;
    serde_json::from_value::<LegacyCacheValue>(encoded).ok()
}

// async_increment_cache writes bare floats, so whole-number values of either JSON representation stay whole
fn normalized_whole_numbers(value: &Json) -> Json {
    match value {
        Json::Number(number) => whole_i64(number).map_or_else(
            || Json::Number(number.clone()),
            |whole| Json::Number(Number::from(whole)),
        ),
        Json::Bool(flag) => Json::Bool(*flag),
        Json::Text(text) => Json::Text(text.clone()),
        Json::Null => Json::Null,
        Json::List(items) => Json::List(items.iter().map(normalized_whole_numbers).collect()),
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), normalized_whole_numbers(item)))
                .collect(),
        ),
    }
}
