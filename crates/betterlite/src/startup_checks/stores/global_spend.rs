use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::backend::AuthCacheTier as _;
use betterlite_auth::auth_cache::{AuthCache, AuthCacheError, WriteOptions, WriteTtl};
use betterlite_auth::auth_model_budgets::global_spend::{
    GlobalSpendFetcher, PROXY_BUDGET_LOOKUP, ProxyBudgetRows,
};
use betterlite_auth::auth_model_budgets::rows::SpendReadError;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::backend::{BackendError, Ttl};
use betterlite_cache::coordinator::{AsyncCacheProtocol, CoordinatorError};
use betterlite_cache::dual_cache::{DualCache, cache_from_json};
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
    pub cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
}

// The request fetcher owns its memory cache and the coordinator. Startup also
// warms the gateway auth cache, whose writes have a separate, typed error.
pub(super) struct FetcherCache<'store>(pub(super) &'store DatabaseGlobalSpend);

#[derive(Debug, Error)]
pub(super) enum FetcherCacheError {
    #[error("the global spend cache value is not a decimal")]
    Number(#[source] serde_json::Error),
    #[error("the global spend cache value could not be serialized")]
    Payload(#[source] serde_json::Error),
    #[error("encoding or writing the global spend cache entry failed")]
    Write(#[from] AuthCacheError),
    #[error("the request spend cache failed")]
    Backend(#[from] BackendError),
    #[error(transparent)]
    Deadline(#[from] StoreDeadlineError),
}

fn spend_payload(value: CacheValue) -> Result<Json, FetcherCacheError> {
    if let CacheValue::Text(text) = value {
        return Number::from_str(&text)
            .map(Json::Number)
            .map_err(FetcherCacheError::Number);
    }
    // A request that led the load may have left an arbitrary-precision
    // JSON number in the memory cache's object representation.
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(FetcherCacheError::Payload)
}

#[async_trait]
impl AsyncCacheProtocol for FetcherCache<'_> {
    type Error = FetcherCacheError;

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, Self::Error> {
        within_deadline(
            "global spend cache read",
            self.0.fetcher.default_deadline_seconds,
            self.0.cached_spend(key),
        )
        .await?
    }

    async fn async_set_cache(
        &self,
        key: &str,
        value: CacheValue,
        ttl: Ttl,
    ) -> Result<(), Self::Error> {
        let payload = spend_payload(value)?;
        within_deadline(
            "global spend cache write",
            self.0.fetcher.default_deadline_seconds,
            self.0.publish_spend(key, &payload, ttl),
        )
        .await??;
        Ok(())
    }
}

impl DatabaseGlobalSpend {
    async fn cached_spend(&self, key: &str) -> Result<Option<CacheValue>, FetcherCacheError> {
        if let Some(payload) = self.cache.async_get(key, false).await {
            let value = cache_from_json(&payload).map_err(AuthCacheError::from)?;
            let stored = self.cache_request_spend(key, value, None).await?;
            return Ok(Some(stored));
        }
        let Some(value) = self.fetcher.cache.async_get_cache(key).await? else {
            return Ok(None);
        };
        let payload = spend_payload(value)?;
        let stored = self.publish_spend(key, &payload, None).await?;
        Ok(Some(stored))
    }

    async fn publish_spend(
        &self,
        key: &str,
        payload: &Json,
        ttl: Ttl,
    ) -> Result<CacheValue, FetcherCacheError> {
        let value = cache_from_json(payload).map_err(AuthCacheError::from)?;
        self.cache
            .async_set(
                Some(key),
                payload,
                WriteOptions {
                    ttl: ttl.map(|seconds| WriteTtl { seconds }),
                    local_only: false,
                    refresh_ttl: false,
                },
            )
            .await?;
        self.cache_request_spend(key, value, ttl).await
    }

    async fn cache_request_spend(
        &self,
        key: &str,
        value: CacheValue,
        ttl: Ttl,
    ) -> Result<CacheValue, FetcherCacheError> {
        let expiry = ttl.or_else(|| self.cache.tier(key).memory_ttl());
        self.fetcher
            .cache
            .async_set_cache(key, value.clone(), expiry)
            .await?;
        Ok(value)
    }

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
        let load = move || async move {
            let spend = bounded_db_lookup(lookup, request, &fetcher.tasks)
                .await
                .map_err(SpendReadError::Deadline)??;
            Ok::<_, SpendReadError>(spend.map_or_else(
                || CacheValue::Null,
                |amount| CacheValue::Text(amount.to_string()),
            ))
        };
        let _loaded = fetcher
            .coordinator
            .get_or_load(GLOBAL_PROXY_SPEND_CACHE_KEY, &FetcherCache(self), load)
            .await
            .map_err(spend_fetch_error)?;
        Ok(())
    }
}

fn spend_fetch_error(error: CoordinatorError<FetcherCacheError, SpendReadError>) -> PortError {
    let CoordinatorError::Cache {
        source: FetcherCacheError::Deadline(expired),
        ..
    } = error
    else {
        return PortError::from_error(error);
    };
    PortError::from_error(expired)
}

#[async_trait]
impl GlobalSpendFetch for DatabaseGlobalSpend {
    async fn fetch_global_spend(&self) -> Result<(), PortError> {
        self.fetch_rows().await
    }
}
