use async_trait::async_trait;
use betterlite_anthropic::cache_aware_routing::{
    services::{CacheCostService, MinimumCacheTokens, PriceRequest, ScenarioRequest},
    types::{CacheCostScenario, CacheTokenBuckets},
};
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_core::{
    cost::prompt_cache_scenarios::{
        PriceEnvironment, cache_cost_scenario::cache_cost_scenario,
        price_cache_tokens::price_cache_tokens, service::PromptCacheMinimum,
        token_buckets::token_buckets,
    },
    message_utilities::prompt_cache_checks::PromptCacheSettings,
};
use betterlite_db::postgres_store::{errors::DbError, rows::Query, session::PostgresStore};
use betterlite_logging::cache_observer::ObservationCache;
use betterlite_models::{
    decisions::Json,
    price_lookup::{PriceLookup, PricedModel},
    savings_pricing::context::{ModelIdentity, SavingsPricingContext},
};
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_server_ops::prompt_cache_routes::requests::RawRows;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use std::sync::{Arc, PoisonError};

use super::Host;
use crate::cost_service::CostService;
use crate::spend::{
    reports::query_service::query_raw_rows, runtime::pricing::SpendPricingSource as _,
};

pub(super) struct Rows(pub(super) Arc<PostgresStore>);
#[async_trait]
impl RawRows for Rows {
    async fn query(&self, query: &Query<'_>) -> Result<Vec<String>, DbError> {
        query_raw_rows(&self.0, query).await
    }
}

#[derive(Clone)]
pub(super) struct Prices(pub(super) Arc<CostService<ProviderFormulas>>);

impl SavingsPricingContext for Prices {
    fn resolve_model(&self, model: &str, provider: Option<&str>) -> Option<ModelIdentity> {
        self.0.resolve_model(model, provider)
    }
    async fn deployment_price(
        &self,
        deployment_id: Option<&str>,
        model: &str,
    ) -> Option<PricedModel> {
        self.0
            .deployment_price(deployment_id, model)
            .await
            .or_else(|| {
                self.public_lookup()
                    .effective_priced_model(deployment_id?, None)
            })
    }
    fn public_lookup(&self) -> &dyn PriceLookup {
        self.0.public_lookup()
    }
}

impl CacheCostService for Prices {
    fn buckets(&self, prefix: i64, suffix: i64, read: i64, ttl: u32) -> CacheTokenBuckets {
        token_buckets(prefix, suffix, read, ttl)
    }
    fn scenario(
        &self,
        request: &ScenarioRequest<'_>,
        moment: DateTime<Utc>,
    ) -> Option<CacheCostScenario> {
        cache_cost_scenario(
            &PriceEnvironment {
                lookup: &self.0.lookup,
                database: &self.0.database,
            },
            moment,
            request,
        )
    }
    fn price(&self, request: &PriceRequest<'_>, moment: DateTime<Utc>) -> Option<Decimal> {
        price_cache_tokens(
            &PriceEnvironment {
                lookup: &self.0.lookup,
                database: &self.0.database,
            },
            moment,
            request,
        )
    }
}

impl MinimumCacheTokens for Host {
    fn minimum_tokens(&self, model: &str) -> i64 {
        PromptCacheMinimum {
            settings: PromptCacheSettings::default(),
            catalog: self.prices.0.lookup.resolution().catalog,
        }
        .minimum_tokens(model)
    }
}

#[async_trait]
impl ObservationCache for Host {
    async fn get(&self, key: &str) -> Option<Json> {
        self.logging
            .internal_usage_cache()
            .async_get_cache(key, false)
            .await
    }
    async fn set(&self, key: &str, value: &Json, ttl_seconds: f64, local_only: bool) {
        let options = CacheOptions {
            ttl: Some(ttl_seconds),
            local_only,
            refresh_ttl: false,
        };
        self.logging
            .internal_usage_cache()
            .async_set_cache(key, value, options)
            .await;
    }
    fn has_redis(&self) -> bool {
        let cache = self.logging.internal_usage_cache();
        cache
            .redis_cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }
}
