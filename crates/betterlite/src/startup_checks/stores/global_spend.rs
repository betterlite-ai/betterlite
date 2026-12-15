use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_model_budgets::global_spend::{
    GlobalSpendFetcher, PROXY_BUDGET_LOOKUP, ProxyBudgetRows,
};
use betterlite_auth::auth_model_budgets::rows::SpendReadError;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_cache::backend::{BackendError, CacheBackend, Ttl};
use betterlite_cache::coordinator::AsyncCacheProtocol;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::database_failures::deadline::{DbLookupError, LookupRequest, bounded_db_lookup};

use crate::startup_checks::spend::GlobalSpendFetch;

pub struct DatabaseGlobalSpend {
    pub fetcher: Arc<GlobalSpendFetcher>,
}

struct FetcherCache<'cache>(&'cache dyn CacheBackend);

#[async_trait]
impl AsyncCacheProtocol for FetcherCache<'_> {
    type Error = BackendError;

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, Self::Error> {
        self.0.async_get_cache(key).await
    }

    async fn async_set_cache(
        &self,
        key: &str,
        value: CacheValue,
        ttl: Ttl,
    ) -> Result<(), Self::Error> {
        self.0.async_set_cache(key, value, ttl).await
    }
}

impl DatabaseGlobalSpend {
    pub(super) async fn fetch_rows(&self) -> Result<(), PortError> {
        let fetcher = self.fetcher.as_ref();
        let rows: Arc<dyn ProxyBudgetRows> = Arc::clone(&fetcher.rows);
        let lookup = async move { Ok::<_, DbLookupError>(rows.find_proxy_budget().await) };
        let request = LookupRequest {
            name: PROXY_BUDGET_LOOKUP,
            deadline_seconds: None,
            default_deadline_seconds: fetcher.default_deadline_seconds,
            tracker: fetcher.tracker.as_ref(),
        };
        let tasks = &fetcher.tasks;
        let load = move || async move {
            let spend = bounded_db_lookup(lookup, request, tasks)
                .await
                .map_err(SpendReadError::Deadline)??;
            Ok::<_, SpendReadError>(spend.map_or_else(
                || CacheValue::Null,
                |amount| CacheValue::Text(amount.to_string()),
            ))
        };
        let cache = FetcherCache(fetcher.cache.as_ref());
        let _loaded = fetcher
            .coordinator
            .get_or_load(GLOBAL_PROXY_SPEND_CACHE_KEY, &cache, load)
            .await
            .map_err(PortError::from_error)?;
        Ok(())
    }
}

#[async_trait]
impl GlobalSpendFetch for DatabaseGlobalSpend {
    async fn fetch_global_spend(&self) -> Result<(), PortError> {
        self.fetch_rows().await
    }
}
