use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_values::spend_reads::{CachedSpend, SpendCache};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::key_info::spend::DatabaseSpend;
use betterlite_server_management::user_info::error::{UserInfoBuildError, UserInfoError};
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use crate::budget_services::BudgetServices;
use crate::shadow_evaluation::pipeline::JobSpendReader;

// The composition root installs B8481's budget services after the router exists, so the route reads the cell per request.
pub(super) trait CountersSource: Send + Sync {
    fn counters(&self) -> Option<Arc<dyn JobSpendReader>>;
}

pub(super) struct BudgetCounters {
    pub(super) budget: Arc<Mutex<Option<Arc<BudgetServices>>>>,
}

impl CountersSource for BudgetCounters {
    // the cell only turns non-empty inside the composition root's build, which this crate's tests cannot reach
    #[cfg_attr(test, mutants::skip)]
    fn counters(&self) -> Option<Arc<dyn JobSpendReader>> {
        let installed = self.budget.lock().unwrap_or_else(PoisonError::into_inner);
        installed
            .as_ref()
            .and_then(|services| services.spend_counters())
            .map(|counters| counters.reader)
    }
}

// The limiter's shared counter reader, shaped like the dual cache both projections already read.
pub(super) struct LimiterSpend {
    reader: Arc<dyn JobSpendReader>,
}

impl SpendCache for LimiterSpend {
    type Error = Infallible;

    fn redis_batch_get(
        &self,
        _keys: &[String],
    ) -> impl Future<Output = Result<Option<BTreeMap<String, CachedSpend>>, Infallible>> + Send
    {
        // the counters sit behind the reader, and this route can see no Redis tier of its own
        ready(Ok(None))
    }

    async fn memory_batch_get(&self, keys: &[String]) -> Option<Vec<Option<CachedSpend>>> {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            let spend = self
                .reader
                .read_spend(key, Decimal::ZERO, Decimal::MAX)
                .await
                .unwrap_or(Decimal::ZERO);
            values.push(Some(CachedSpend::Number(spend)));
        }
        Some(values)
    }
}

// Both sources answer the same SpendCache reads; the route picks the one the deployment has.
pub(super) enum UsageSpend {
    Limiter(LimiterSpend),
    Database(DatabaseSpend),
}

impl SpendCache for UsageSpend {
    type Error = Infallible;

    fn redis_batch_get(
        &self,
        keys: &[String],
    ) -> impl Future<Output = Result<Option<BTreeMap<String, CachedSpend>>, Infallible>> + Send
    {
        async move {
            match self {
                Self::Limiter(spend) => SpendCache::redis_batch_get(spend, keys).await,
                Self::Database(spend) => SpendCache::redis_batch_get(spend, keys).await,
            }
        }
    }

    fn memory_batch_get(
        &self,
        keys: &[String],
    ) -> impl Future<Output = Option<Vec<Option<CachedSpend>>>> + Send {
        async move {
            match self {
                Self::Limiter(spend) => SpendCache::memory_batch_get(spend, keys).await,
                Self::Database(spend) => SpendCache::memory_batch_get(spend, keys).await,
            }
        }
    }
}

// The limiter's counters win when B8481 installed them; otherwise the route reads its own database-backed cache.
pub(super) fn spend_cache(
    database: Option<&Arc<PostgresStore>>,
    counters: Option<Arc<dyn JobSpendReader>>,
    durations: &Arc<dyn DurationParser + Send + Sync>,
    tasks: &TaskTracker,
) -> Result<Option<UsageSpend>, UserInfoError> {
    if let Some(reader) = counters {
        return Ok(Some(UsageSpend::Limiter(LimiterSpend { reader })));
    }
    let Some(pool) = database else {
        return Ok(None);
    };
    let spend = DatabaseSpend::new(pool.as_ref().clone(), Arc::clone(durations), tasks.clone())
        .map_err(UserInfoBuildError::from)?;
    Ok(Some(UsageSpend::Database(spend)))
}
