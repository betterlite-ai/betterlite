use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_cache::backend::memory::{MemoryCacheOps as _, local::LocalMemoryOps};
use betterlite_cache::batch_reads::{BatchReadOptions, BatchReads as _};
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_cache::types::pipeline::RedisPipelineIncrement;
use betterlite_core::api::batch_enqueued_refund::{
    BatchEnqueuedRefundError, BatchEnqueuedRefundInput, BatchEnqueuedRefundResult,
    EnqueuedTokenRefund, record::ReservationRecord, store::EnqueuedLocalStore,
};
use betterlite_core::api::batch_enqueued_reserve::{
    BatchEnqueuedTokenReservation, store::BatchEnqueuedReserveError,
};
use betterlite_models::decisions::Json;
use betterlite_rate_limit::concurrency_gauges::cache::{GaugeCache, GaugeCacheValue};
use betterlite_rate_limit::limiter_records::CacheCounterValue;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::rate_limit_window_store::{CounterCache, RedisCacheKind};
use betterlite_rate_limit::token_adjustments::store::UsageIncrements;
use betterlite_redis::cache_primitives::pipeline_increment::IncrementOperation;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use num_traits::ToPrimitive as _;
use serde_json::Number;

use crate::proxy_logging::v3_limiter::scripts::BatchScripts;

pub type RefundResult<T> = Result<T, BatchEnqueuedRefundError>;
pub type BatchGrant = BatchEnqueuedTokenReservation;
pub type CounterEntries = Vec<Option<CacheCounterValue>>;
pub type GaugeEntries = Vec<Option<GaugeCacheValue>>;
pub struct UsageCachePorts {
    pub cache: Arc<DualCache<LocalMemoryOps>>,
}
#[async_trait::async_trait]
impl CounterCache for UsageCachePorts {
    async fn get_cache(&self, key: &str, local_only: bool) -> Option<CacheCounterValue> {
        let counter = counter_from_json(&self.cache.async_get_cache(key, local_only).await?)?;
        // Settlement writes floating-point deltas. Atomic checks need exact integers,
        // while batch readers and gauges keep the stored numeric representation.
        if let CacheCounterValue::Float(amount) = counter
            && amount.fract() == 0.0_f64
            && let Some(whole) = amount.to_i64()
        {
            return Some(CacheCounterValue::Int(whole));
        }
        Some(counter)
    }
    async fn set_cache(&self, key: &str, value: CacheCounterValue, ttl: i64, local_only: bool) {
        if let Some(json) = counter_to_json(&value) {
            let options = cache_options(ttl.to_f64(), local_only);
            self.cache.async_set_cache(key, &json, options).await;
        }
    }
    async fn batch_get_cache(&self, keys: &[String], local_only: bool) -> Option<CounterEntries> {
        let options = batch_options(local_only);
        let stored = self.cache.async_batch_get_cache(keys, options).await?;
        Some(map_entries(&stored, counter_from_json))
    }
    fn redis_cache_kind(&self) -> Option<RedisCacheKind> {
        let family = {
            let guard = self
                .cache
                .redis_cache
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            guard.as_ref()?.transport.family
        };
        Some(match family {
            RedisCacheFamily::Standalone => RedisCacheKind::Standalone,
            RedisCacheFamily::Cluster => RedisCacheKind::Cluster,
        })
    }
}
#[async_trait::async_trait]
impl GaugeCache for UsageCachePorts {
    async fn get(&self, key: &str, local_only: bool) -> Option<GaugeCacheValue> {
        gauge_from_json(&self.cache.async_get_cache(key, local_only).await?)
    }
    async fn set(&self, key: &str, value: GaugeCacheValue, ttl: Duration, local_only: bool) {
        if let Some(json) = gauge_to_json(&value) {
            let options = cache_options(Some(ttl.as_secs_f64()), local_only);
            self.cache.async_set_cache(key, &json, options).await;
        }
    }
    async fn batch_get(&self, keys: &[String], local_only: bool) -> Option<GaugeEntries> {
        let options = batch_options(local_only);
        let stored = self.cache.async_batch_get_cache(keys, options).await?;
        Some(map_entries(&stored, gauge_from_json))
    }
}
#[async_trait::async_trait]
impl UsageIncrements for UsageCachePorts {
    async fn increment(&self, operation: &IncrementOperation) {
        let options = cache_options(operation.ttl.and_then(|seconds| seconds.to_f64()), false);
        let step = operation.increment_value;
        let _counted = self
            .cache
            .async_increment_cache(&operation.key, step, options)
            .await;
    }
    async fn increment_pipeline(&self, operations: &[IncrementOperation]) {
        let plan: Vec<RedisPipelineIncrement> = operations.iter().map(pipeline_increment).collect();
        let cache = &self.cache;
        let _results = cache.async_increment_cache_pipeline(&plan, false).await;
    }
    async fn set_local_counter(&self, key: &str, value: f64, ttl: Option<i64>) {
        if let Some(number) = Number::from_f64(value) {
            let options = cache_options(ttl.and_then(|seconds| seconds.to_f64()), true);
            let stored = Json::Number(number);
            self.cache.async_set_cache(key, &stored, options).await;
        }
    }
}
pub struct UsageLocalStore {
    pub cache: Arc<DualCache<LocalMemoryOps>>,
}
impl EnqueuedLocalStore for UsageLocalStore {
    fn counter(&mut self, counter_key: &str) -> RefundResult<i64> {
        match self.cache.get_cache(counter_key, true) {
            None | Some(Json::Null) => Ok(0),
            Some(Json::Number(number)) => number.as_i64().ok_or_else(|| {
                BatchEnqueuedRefundError::from(BatchEnqueuedReserveError::StoredCounter)
            }),
            Some(Json::Text(text)) => text.parse::<i64>().ok().ok_or_else(|| {
                BatchEnqueuedRefundError::from(BatchEnqueuedReserveError::StoredCounter)
            }),
            Some(Json::Bool(_) | Json::List(_) | Json::Object(_)) => Err(
                BatchEnqueuedRefundError::from(BatchEnqueuedReserveError::StoredCounter),
            ),
        }
    }
    fn set_counter(&mut self, counter_key: &str, value: i64, ttl_seconds: i64) -> RefundResult<()> {
        let options = cache_options(ttl_seconds.to_f64(), true);
        let stored = Json::Number(Number::from(value));
        self.cache.set_cache(counter_key, &stored, options);
        Ok(())
    }
    fn delete(&mut self, key: &str) {
        let _deleted = self.cache.in_memory_cache.delete_cache(key);
    }
    fn record(&mut self, record_key: &str) -> RefundResult<Option<Vec<u8>>> {
        let Some(stored) = self.cache.get_cache(record_key, true) else {
            return Ok(None);
        };
        if let Json::Text(text) = stored {
            return Ok(Some(text.into_bytes()));
        }
        serde_json::to_vec(&stored)
            .map(Some)
            .map_err(|source| BatchEnqueuedRefundError::Encode {
                source: Box::new(source),
            })
    }
    fn set_record(&mut self, record_key: &str, record: &str, ttl_seconds: i64) -> RefundResult<()> {
        // The memory cache decodes JSON on read, so quote the record to preserve its original text.
        let encoded =
            serde_json::to_string(record).map_err(|source| BatchEnqueuedRefundError::Encode {
                source: Box::new(source),
            })?;
        let options = cache_options(ttl_seconds.to_f64(), true);
        self.cache
            .set_cache(record_key, &Json::Text(encoded), options);
        Ok(())
    }
}
pub struct UsageBatchTokenStore {
    pub service: EnqueuedTokenRefund<BatchScripts, UsageLocalStore>,
}
#[async_trait::async_trait]
impl BatchEnqueuedTokenStore for UsageBatchTokenStore {
    async fn save_reservation(&self, batch_id: &str, reservation: &BatchGrant) -> RefundResult<()> {
        let input = BatchEnqueuedRefundInput::Save {
            batch_id: batch_id.to_owned(),
            reservation: ReservationRecord::from(reservation),
        };
        let _outcome = self.service.run(&input).await?;
        Ok(())
    }
    async fn pop_reservation(&self, batch_id: &str) -> RefundResult<Option<ReservationRecord>> {
        let input = BatchEnqueuedRefundInput::Pop {
            batch_id: batch_id.to_owned(),
        };
        let outcome = self.service.run(&input).await?;
        if let BatchEnqueuedRefundResult::Popped(record) = outcome {
            return Ok(record);
        }
        Ok(None)
    }
    async fn refund(&self, reservation: &ReservationRecord) -> RefundResult<()> {
        let input = BatchEnqueuedRefundInput::Refund {
            reservation: reservation.clone(),
        };
        let _outcome = self.service.run(&input).await?;
        Ok(())
    }
}
const fn cache_options(ttl: Option<f64>, local_only: bool) -> CacheOptions {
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
fn map_entries<T>(stored: &[Option<Json>], convert: fn(&Json) -> Option<T>) -> Vec<Option<T>> {
    stored
        .iter()
        .map(|entry| entry.as_ref().and_then(convert))
        .collect()
}
fn pipeline_increment(op: &IncrementOperation) -> RedisPipelineIncrement {
    RedisPipelineIncrement {
        key: op.key.clone(),
        increment_value: op.increment_value,
        ttl: op.ttl,
    }
}
fn counter_from_json(value: &Json) -> Option<CacheCounterValue> {
    match value {
        Json::Text(text) => Some(CacheCounterValue::Text(text.clone())),
        Json::List(items) => counter_bytes_from_json(items).map(CacheCounterValue::Bytes),
        Json::Number(number) => counter_number_from_json(number),
        Json::Null | Json::Bool(_) | Json::Object(_) => None,
    }
}
fn counter_bytes_from_json(items: &[Json]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(items.len());
    for element in items {
        let Json::Number(number) = element else {
            return None;
        };
        let value = number.as_u64()?;
        bytes.push(u8::try_from(value).ok()?);
    }
    Some(bytes)
}
fn counter_number_from_json(number: &Number) -> Option<CacheCounterValue> {
    number
        .as_i64()
        .map(CacheCounterValue::Int)
        .or_else(|| number.as_f64().map(CacheCounterValue::Float))
}
fn counter_to_json(value: &CacheCounterValue) -> Option<Json> {
    if let CacheCounterValue::Int(whole) = value {
        return Some(Json::Number(Number::from(*whole)));
    }
    if let CacheCounterValue::Float(float) = value {
        return Number::from_f64(*float).map(Json::Number);
    }
    if let CacheCounterValue::Text(text) = value {
        return Some(Json::Text(text.clone()));
    }
    if let CacheCounterValue::Bytes(bytes) = value {
        let items = bytes
            .iter()
            .map(|element| Json::Number(Number::from(*element)))
            .collect();
        return Some(Json::List(items));
    }
    None
}
fn gauge_from_json(value: &Json) -> Option<GaugeCacheValue> {
    let Json::Object(_) = value else {
        return counter_from_json(value).map(GaugeCacheValue::Counter);
    };
    serde_json::from_str(&serde_json::to_string(value).ok()?)
        .ok()
        .map(GaugeCacheValue::Registry)
}
fn gauge_to_json(value: &GaugeCacheValue) -> Option<Json> {
    match value {
        GaugeCacheValue::Registry(registry) => {
            serde_json::from_str(&serde_json::to_string(registry).ok()?).ok()
        }
        GaugeCacheValue::Counter(counter) => counter_to_json(counter),
    }
}
