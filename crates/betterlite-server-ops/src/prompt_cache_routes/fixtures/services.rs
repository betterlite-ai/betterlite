#![cfg(any(test, feature = "testing"))]

use super::Fixture;
use betterlite_anthropic::cache_aware_routing::{
    services::{CacheCostService, MinimumCacheTokens, PriceRequest, ScenarioRequest},
    types::{CacheCostScenario, CacheTokenBuckets},
};
use betterlite_logging::cache_observer::ObservationCache;
use betterlite_models::{
    decisions::Json,
    price_lookup::{PriceLookup, PriceRecord, PricedModel},
    savings_pricing::context::{ModelIdentity, SavingsPricingContext},
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use std::future::{Future, ready};

#[async_trait::async_trait]
impl ObservationCache for Fixture {
    async fn get(&self, _key: &str) -> Option<Json> {
        None
    }
    async fn set(&self, _key: &str, _value: &Json, _ttl: f64, _local: bool) {}
    fn has_redis(&self) -> bool {
        false
    }
}
impl CacheCostService for Fixture {
    fn buckets(
        &self,
        prefix_tokens: i64,
        suffix_tokens: i64,
        read_tokens: i64,
        _ttl: u32,
    ) -> CacheTokenBuckets {
        CacheTokenBuckets {
            uncached_input_tokens: suffix_tokens,
            cache_read_input_tokens: read_tokens,
            cache_creation_5m_input_tokens: prefix_tokens.saturating_sub(read_tokens),
            cache_creation_1h_input_tokens: 0,
        }
    }
    fn scenario(
        &self,
        request: &ScenarioRequest<'_>,
        _moment: DateTime<Utc>,
    ) -> Option<CacheCostScenario> {
        Some(CacheCostScenario {
            tokens: *request.tokens,
            input_cost: Decimal::ONE,
        })
    }
    fn price(&self, _request: &PriceRequest<'_>, _moment: DateTime<Utc>) -> Option<Decimal> {
        None
    }
}
impl MinimumCacheTokens for Fixture {
    fn minimum_tokens(&self, _model: &str) -> i64 {
        1
    }
}
impl SavingsPricingContext for Fixture {
    fn resolve_model(&self, _model: &str, _provider: Option<&str>) -> Option<ModelIdentity> {
        None
    }
    fn deployment_price(
        &self,
        _id: Option<&str>,
        _model: &str,
    ) -> impl Future<Output = Option<PricedModel>> + Send {
        ready(self.price.clone())
    }
    fn public_lookup(&self) -> &dyn PriceLookup {
        self
    }
}
impl PriceLookup for Fixture {
    fn effective_model_info(&self, _model: &str, _provider: Option<&str>) -> Option<PriceRecord> {
        None
    }
    fn raw_cost_map_entry(&self, _key: &str) -> Option<PriceRecord> {
        None
    }
    fn effective_priced_model(&self, _model: &str, _provider: Option<&str>) -> Option<PricedModel> {
        None
    }
}
