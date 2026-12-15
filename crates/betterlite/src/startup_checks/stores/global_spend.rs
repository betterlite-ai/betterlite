use std::future::Future;
use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::backend::AuthCacheTier;
use betterlite_auth::auth_cache::{AuthCache, WriteOptions, WriteTtl};
use betterlite_auth::auth_model_budgets::global_spend::{
    GlobalSpendFetcher, PROXY_BUDGET_LOOKUP, ProxyBudgetRows,
};
use betterlite_auth::auth_model_budgets::rows::SpendReadError;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_cache::backend::{BackendError, CacheBackend, Ttl};
use betterlite_cache::coordinator::{AsyncCacheProtocol, CoordinatorError};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::database_failures::deadline::{DbLookupError, LookupRequest, bounded_db_lookup};
use betterlite_models::decisions::Json;
use serde::Serialize;
use serde::de::DeserializeOwned;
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
    pub(crate) cache: Arc<AuthCache<T>>,
}

#[async_trait]
impl<T: AuthCacheTier + 'static> CacheBackend for SharedAuthCacheBackend<T> {
    fn default_ttl(&self) -> i64 {
        60_i64
    }

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, BackendError> {
        self.cache.async_get(key, false).await.map_or_else(
            || Ok(None),
            |value| decode_shared_cache_value(value).map(Some),
        )
    }

    #[rustfmt::skip]
    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), BackendError> {
        set_shared_auth_cache(&self.cache, key, value, ttl).await
    }
}

fn decode_shared_cache_value(value: Json) -> Result<CacheValue, BackendError> {
    if let Json::Number(number) = &value {
        return Ok(CacheValue::Text(number.to_string()));
    }
    serialized_cache_value(value, "shared auth cache decode")
}

fn encode_shared_cache_value(value: CacheValue) -> Result<Json, BackendError> {
    if let CacheValue::Text(text) = &value {
        return Number::from_str(text)
            .map(Json::Number)
            .map_err(|_source| BackendError::Unsupported("shared auth cache number"));
    }
    serialized_cache_value(value, "shared auth cache encode")
}

fn serialized_cache_value<Input, Output>(
    value: Input,
    error: &'static str,
) -> Result<Output, BackendError>
where
    Input: Serialize,
    Output: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|_source| BackendError::Unsupported(error))
}

async fn set_shared_auth_cache<T>(
    cache: &AuthCache<T>,
    key: &str,
    value: CacheValue,
    ttl: Ttl,
) -> Result<(), BackendError>
where
    T: AuthCacheTier + 'static,
{
    let json = encode_shared_cache_value(value)?;
    cache
        .async_set(
            Some(key),
            &json,
            WriteOptions {
                ttl: ttl.map(|seconds| WriteTtl { seconds }),
                local_only: false,
                refresh_ttl: false,
            },
        )
        .await
        .map_err(|_source| BackendError::Unsupported("shared auth cache write"))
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
        bounded_cache_operation(
            "global spend cache read",
            self.deadline_seconds,
            self.cache.async_get_cache(key),
        )
        .await
    }

    #[rustfmt::skip]
    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Self::Error> {
        bounded_cache_operation("global spend cache write", self.deadline_seconds, self.cache.async_set_cache(key, value, ttl)).await
    }
}

async fn bounded_cache_operation<Output, Work>(
    operation: &'static str,
    deadline_seconds: f64,
    work: Work,
) -> Result<Output, FetcherCacheError>
where
    Work: CacheOperation<Output>,
{
    within_deadline(operation, deadline_seconds, work)
        .await?
        .map_err(FetcherCacheError::from)
}

trait CacheOperation<Output>: Future<Output = Result<Output, BackendError>> + Send {}

impl<Output, Work> CacheOperation<Output> for Work where
    Work: Future<Output = Result<Output, BackendError>> + Send
{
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
        let load = move || async move {
            let spend = bounded_db_lookup(lookup, request, &fetcher.tasks)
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
            .map_err(|error| {
                let CoordinatorError::Cache {
                    source: FetcherCacheError::Deadline(expired),
                    ..
                } = error
                else {
                    return PortError::from_error(error);
                };
                PortError::from_error(expired)
            })?;
        Ok(())
    }
}

#[async_trait]
impl GlobalSpendFetch for DatabaseGlobalSpend {
    async fn fetch_global_spend(&self) -> Result<(), PortError> {
        self.fetch_rows().await
    }
}
