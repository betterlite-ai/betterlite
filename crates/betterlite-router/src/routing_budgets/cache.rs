use async_trait::async_trait;
use betterlite_context::local_ttl_cache::CacheValue;
use rust_decimal::Decimal;
use std::{collections::BTreeMap, sync::PoisonError};

use crate::budget_increment::dual::DualWindowCache;
use crate::budget_increment::window::WindowRedis;
use crate::routing_budget_state::spend_redis::{SpendRead, SpendRedis};

#[async_trait]
impl<R> SpendRedis for DualWindowCache<R>
where
    R: WindowRedis + SpendRedis,
{
    async fn read_spends(&self, keys: &[String]) -> SpendRead {
        let mut values = BTreeMap::new();
        let shared_keys = {
            let mut missing = Vec::new();
            let mut memory = self.memory.lock().unwrap_or_else(PoisonError::into_inner);
            for key in keys {
                let value = memory.get(key).unwrap_or_else(|_error| {
                    tracing::warn!("local budget spend unavailable");
                    None
                });
                if let Some(CacheValue::Object(fields)) = value
                    && let Some(CacheValue::Text(text)) = fields.get("spend")
                    && let Ok(spend) = text.parse::<Decimal>()
                {
                    values.insert(key.clone(), Some(spend));
                } else {
                    missing.push(key.clone());
                }
            }
            drop(memory);
            missing
        };
        if let (Some(redis), [_, ..]) = (&self.redis, shared_keys.as_slice()) {
            match redis.read_spends(&shared_keys).await {
                SpendRead::Values(shared) => values.extend(shared),
                SpendRead::Failed => {
                    tracing::warn!("shared budget spend unavailable, using local values");
                }
            }
        }
        SpendRead::Values(values)
    }
}
