use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_router::budget_increment::dual::DualWindowCache;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::provider_budget_view::cache::SpendCache;
use betterlite_router::provider_budget_view::error::ProviderBudgetViewError;
use betterlite_router::routing_budget_state::spend_redis::{SpendRead, SpendRedis};
use betterlite_router::routing_value_store::Clock;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;

// the dual cache the view reads only when no Redis is set, so its expiry comes from the memory tier alone
pub(super) struct MemorySpend {
    pub(super) cache: Arc<DualWindowCache<RedisCacheWindow>>,
    pub(super) clock: Clock,
}

pub(super) struct RedisSpend(pub(super) RedisCacheWindow);

#[async_trait]
impl SpendCache for MemorySpend {
    async fn spend(&self, key: &str) -> Result<Option<Decimal>, ProviderBudgetViewError> {
        window_spend(self.cache.as_ref(), key).await
    }

    async fn expiry_seconds(&self, key: &str) -> Option<f64> {
        let entries = self
            .cache
            .memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ttl_entries();
        let (_stored, expiry) = entries
            .into_iter()
            .find(|(stored, _expiry)| stored == key)?;
        let now = Duration::try_from_secs_f64((self.clock)()).ok()?;
        // the memory tier keeps an absolute expiry, so the reset time counts from what is left of it
        let remaining = Duration::try_from_secs_f64(expiry).ok()?.checked_sub(now)?;
        Some(remaining.as_secs_f64())
    }
}

#[async_trait]
impl SpendCache for RedisSpend {
    async fn spend(&self, key: &str) -> Result<Option<Decimal>, ProviderBudgetViewError> {
        window_spend(&self.0, key).await
    }

    // async_get_ttl answers None for every failure, the open breaker included
    async fn expiry_seconds(&self, key: &str) -> Option<f64> {
        let seconds = self.0.cache.async_get_ttl(key).await.ok().flatten()?;
        seconds.to_f64()
    }
}

async fn window_spend<C>(cache: &C, key: &str) -> Result<Option<Decimal>, ProviderBudgetViewError>
where
    C: SpendRedis,
{
    let keys = [key.to_owned()];
    match cache.read_spends(&keys).await {
        SpendRead::Values(values) => Ok(values.get(key).copied().flatten()),
        SpendRead::Failed => Err(ProviderBudgetViewError::Spend {
            key: key.to_owned(),
        }),
    }
}
