use std::sync::Arc;

use betterlite_auth::auth_key_budgets::spend::SpendReadFailure;
use betterlite_auth::current_spend::CurrentSpendError;
use betterlite_auth::spend_reseed::cache::ReseedCache;
use betterlite_auth::spend_reseed::values::cache_amount;
use betterlite_auth::spend_writes::error::{LayersError, SpendWriteError};
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::DualCache;
use rust_decimal::Decimal;

use super::reservation::NoSettlement;
use crate::shadow_eval_job_loading::attempt::{SpendCounter, SpendFuture};
use crate::shadow_evaluation::pipeline::{JobSpendFuture, JobSpendReader};

// without a settlement backend the projection still reads the limiter's one spend counter cache
pub(crate) struct SpendCounterCache<Memory: MemoryCacheOps> {
    pub(crate) cache: Arc<DualCache<Memory>>,
}

impl<Memory: MemoryCacheOps + 'static> JobSpendReader for SpendCounterCache<Memory> {
    fn read_spend<'reader>(
        &'reader self,
        counter_key: &'reader str,
        fallback_spend: Decimal,
        _max_budget: Decimal,
    ) -> JobSpendFuture<'reader> {
        Box::pin(async move {
            // Redis holds the window total across replicas, the in-memory copy one replica's share
            if self.cache.redis_configured() {
                match self.cache.redis_get(counter_key).await {
                    Ok(Some(stored)) => match cache_amount(&stored) {
                        Ok(amount) => return Ok(amount),
                        Err(error) => {
                            tracing::debug!(counter_key, %error, "the Redis spend is not a number");
                        }
                    },
                    Ok(None) => return Ok(fallback_spend),
                    Err(error) => {
                        tracing::debug!(counter_key, %error, "the Redis spend read failed");
                    }
                }
            }
            match self.cache.memory_get(counter_key).await {
                Ok(Some(stored)) => cache_amount(&stored).map_err(CurrentSpendError::Value),
                Ok(None) => Ok(fallback_spend),
                Err(error) => Err(CurrentSpendError::Cache(SpendReadFailure {
                    message: error.to_string(),
                })),
            }
        })
    }
}

// a shadow job's spend cannot be written without the settlement backend that owns the counters
impl SpendCounter for NoSettlement {
    type Error = SpendWriteError;

    fn add_spend<'counter>(
        &'counter self,
        _counter_key: &'counter str,
        _cost: Decimal,
    ) -> SpendFuture<'counter, (), SpendWriteError> {
        Box::pin(async { Err(SpendWriteError::from(LayersError::Unavailable)) })
    }
}
