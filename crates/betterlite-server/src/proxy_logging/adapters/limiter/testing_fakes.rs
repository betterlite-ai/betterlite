use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::rejection_provider::ProviderResolution;
use betterlite_core::api::batch_enqueued_refund::BatchEnqueuedRefundError;
use betterlite_core::api::batch_enqueued_refund::record::ReservationRecord;
use betterlite_core::api::batch_enqueued_reserve::BatchEnqueuedTokenReservation;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionError, ResolvedModel};
use betterlite_rate_limit::concurrency_gauges::cache::{GaugeCache, GaugeCacheValue};
use betterlite_rate_limit::identity_descriptors::agent_registry::AgentPolicyRegistry;
use betterlite_rate_limit::limiter_records::{
    CacheCounterValue, ModelGroupResolver, TagRateLimit, TagRateLimitResolver,
};
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::rate_limit_window_store::{CounterCache, CounterValues, RedisCacheKind};
use betterlite_rate_limit::request_scopes::deployment_health::{
    DeploymentHealthError, DeploymentHealthSource, DeploymentRef,
};
use betterlite_rate_limit::token_adjustments::store::UsageIncrements;
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslation, GenAiTranslationRequest, InputTokenCounter, ResponsesInput,
    ResponsesInputRequest, TokenCounterRequest, TranslatedChat,
};
use betterlite_redis::cache_primitives::pipeline_increment::IncrementOperation;

// the fake caches a rate-limit hook reads and settles against, with the token increments kept for assertions
#[derive(Default)]
pub(crate) struct FakeCache {
    counters: std::sync::Mutex<BTreeMap<String, CacheCounterValue>>,
    gauges: std::sync::Mutex<BTreeMap<String, GaugeCacheValue>>,
    increments: std::sync::Mutex<Vec<IncrementOperation>>,
}

impl FakeCache {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn increments(&self) -> Vec<IncrementOperation> {
        self.increments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn clear_increments(&self) {
        self.increments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    #[cfg(test)]
    pub(crate) fn active_slots(&self) -> usize {
        self.gauges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|value| match value {
                GaugeCacheValue::Registry(slots) => slots.len(),
                GaugeCacheValue::Counter(_) => 0,
            })
            .sum()
    }
}

#[async_trait]
impl CounterCache for FakeCache {
    async fn get_cache(&self, key: &str, _local_only: bool) -> Option<CacheCounterValue> {
        self.counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    async fn set_cache(&self, key: &str, value: CacheCounterValue, _ttl: i64, _local_only: bool) {
        let _replaced = self
            .counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned(), value);
    }

    async fn batch_get_cache(&self, _keys: &[String], _local_only: bool) -> Option<CounterValues> {
        None
    }

    fn redis_cache_kind(&self) -> Option<RedisCacheKind> {
        None
    }
}

#[async_trait]
impl GaugeCache for FakeCache {
    async fn get(&self, key: &str, _local_only: bool) -> Option<GaugeCacheValue> {
        self.gauges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    async fn set(&self, key: &str, value: GaugeCacheValue, _ttl: Duration, _local_only: bool) {
        let _replaced = self
            .gauges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned(), value);
    }

    async fn batch_get(
        &self,
        _keys: &[String],
        _local_only: bool,
    ) -> Option<Vec<Option<GaugeCacheValue>>> {
        None
    }
}

#[async_trait]
impl UsageIncrements for FakeCache {
    async fn increment(&self, operation: &IncrementOperation) {
        self.increments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(operation.clone());
    }

    async fn increment_pipeline(&self, operations: &[IncrementOperation]) {
        self.increments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(operations);
    }

    async fn set_local_counter(&self, key: &str, value: f64, ttl: Option<i64>) {
        self.increments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(IncrementOperation {
                key: key.to_owned(),
                increment_value: value,
                ttl,
            });
    }
}

pub(crate) struct NoPorts;

impl AgentPolicyRegistry for NoPorts {
    fn agent_by_id(&self, _agent_id: &str) -> Option<AgentResponse> {
        None
    }
}

#[async_trait]
impl DeploymentHealthSource for NoPorts {
    async fn deployments_for_model(
        &self,
        _model: &str,
    ) -> Result<Option<Vec<DeploymentRef>>, DeploymentHealthError> {
        Ok(None)
    }

    async fn failures_this_minute(
        &self,
        _deployment_id: &str,
    ) -> Result<i64, DeploymentHealthError> {
        Ok(0)
    }
}

#[async_trait]
impl TagRateLimitResolver for NoPorts {
    async fn resolve(&self, _tag_names: &[String]) -> BTreeMap<String, TagRateLimit> {
        BTreeMap::new()
    }
}

impl GenAiTranslation for NoPorts {
    fn translate_generate_content(
        &self,
        _request: &GenAiTranslationRequest<'_>,
    ) -> Option<TranslatedChat> {
        None
    }
}

impl ResponsesInput for NoPorts {
    fn transform_responses_api_input(&self, _request: &ResponsesInputRequest<'_>) -> Vec<Json> {
        Vec::new()
    }
}

#[async_trait]
impl InputTokenCounter for NoPorts {
    async fn count_tokens(&self, _request: &TokenCounterRequest<'_>) -> Option<i64> {
        None
    }
}

impl ModelGroupResolver for NoPorts {
    fn resolve(&self, _model: &str) -> Option<String> {
        None
    }
}

impl ProviderResolution for NoPorts {
    fn resolve(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        Err(ResolutionError::MissingProvider {
            model: model.to_owned(),
        })
    }
}

pub(crate) struct NoBatchStore;

#[async_trait]
impl BatchEnqueuedTokenStore for NoBatchStore {
    async fn save_reservation(
        &self,
        _batch_id: &str,
        _reservation: &BatchEnqueuedTokenReservation,
    ) -> Result<(), BatchEnqueuedRefundError> {
        Ok(())
    }

    async fn pop_reservation(
        &self,
        _batch_id: &str,
    ) -> Result<Option<ReservationRecord>, BatchEnqueuedRefundError> {
        Ok(None)
    }

    async fn refund(
        &self,
        _reservation: &ReservationRecord,
    ) -> Result<(), BatchEnqueuedRefundError> {
        Ok(())
    }
}
