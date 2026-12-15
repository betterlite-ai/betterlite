use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::backend::AuthCacheTier;
use betterlite_auth::auth_cache::{AuthCache, WriteOptions};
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
use betterlite_models::decisions::Json;
use serde_json::Number;
use thiserror::Error;

use crate::startup_checks::spend::GlobalSpendFetch;
use crate::startup_checks::stores::deadline::{
    StoreDeadlineError, deadline_budget, within_deadline,
};

pub struct DatabaseGlobalSpend {
    pub fetcher: Arc<GlobalSpendFetcher>,
}

pub struct SharedAuthCacheBackend<T: AuthCacheTier> {
    cache: Arc<AuthCache<T>>,
}

impl<T: AuthCacheTier> SharedAuthCacheBackend<T> {
    #[must_use]
    pub fn new(cache: Arc<AuthCache<T>>) -> Self {
        Self { cache }
    }
}

#[async_trait]
impl<T: AuthCacheTier + 'static> CacheBackend for SharedAuthCacheBackend<T> {
    fn default_ttl(&self) -> i64 {
        60_i64
    }

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, BackendError> {
        let value = self.cache.async_get(key, false).await;
        value.map_or(Ok(None), |json| {
            let converted = match json {
                Json::Number(number) => CacheValue::Text(number.to_string()),
                value => serde_json::to_value(value)
                    .and_then(serde_json::from_value)
                    .map_err(|_source| BackendError::Unsupported("shared auth cache decode"))?,
            };
            Ok(Some(converted))
        })
    }

    async fn async_set_cache(
        &self,
        key: &str,
        value: CacheValue,
        ttl: Ttl,
    ) -> Result<(), BackendError> {
        let json = match value {
            CacheValue::Text(text) => Number::from_str(&text)
                .map(Json::Number)
                .map_err(|_source| BackendError::Unsupported("shared auth cache number"))?,
            other => serde_json::to_value(other)
                .and_then(serde_json::from_value)
                .map_err(|_source| BackendError::Unsupported("shared auth cache encode"))?,
        };
        self.cache
            .async_set(
                Some(key),
                &json,
                WriteOptions {
                    ttl: ttl.map(|seconds| betterlite_auth::auth_cache::WriteTtl { seconds }),
                    ..WriteOptions::default()
                },
            )
            .await
            .map_err(|_source| BackendError::Unsupported("shared auth cache write"))
    }
}

struct FetcherCache<'cache> {
    cache: &'cache dyn CacheBackend,
    deadline_seconds: f64,
}

#[derive(Debug, Error)]
enum FetcherCacheError {
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error(transparent)]
    Deadline(#[from] StoreDeadlineError),
}

#[async_trait]
impl AsyncCacheProtocol for FetcherCache<'_> {
    type Error = FetcherCacheError;

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, Self::Error> {
        within_deadline(
            "global spend cache read",
            self.deadline_seconds,
            self.cache.async_get_cache(key),
        )
        .await?
        .map_err(FetcherCacheError::from)
    }

    async fn async_set_cache(
        &self,
        key: &str,
        value: CacheValue,
        ttl: Ttl,
    ) -> Result<(), Self::Error> {
        within_deadline(
            "global spend cache write",
            self.deadline_seconds,
            self.cache.async_set_cache(key, value, ttl),
        )
        .await?
        .map_err(FetcherCacheError::from)
    }
}

impl DatabaseGlobalSpend {
    pub(super) async fn fetch_rows(&self) -> Result<(), PortError> {
        let fetcher = self.fetcher.as_ref();
        deadline_budget(PROXY_BUDGET_LOOKUP, fetcher.default_deadline_seconds)
            .map_err(PortError::from_error)?;
        let rows: Arc<dyn ProxyBudgetRows> = Arc::clone(&fetcher.rows);
        let lookup = async move { Ok::<_, DbLookupError>(rows.find_proxy_budget().await) };
        let request = LookupRequest {
            name: PROXY_BUDGET_LOOKUP,
            deadline_seconds: Some(fetcher.default_deadline_seconds),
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
        let cache = FetcherCache {
            cache: fetcher.cache.as_ref(),
            deadline_seconds: fetcher.default_deadline_seconds,
        };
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
