use std::num::TryFromIntError;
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
use betterlite_auth::spend_writes::source::SourceSpendCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::backend::{
    BASE_DEFAULT_TTL_SECONDS, BackendError, CacheBackend, CacheResult, Ttl,
};
use betterlite_cache::coordinator::{AsyncCacheProtocol, CoordinatorError};
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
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
    pub(crate) fetcher: Arc<GlobalSpendFetcher>,
    pub(crate) cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
}

#[async_trait]
pub(super) trait StartupSpendCache: SourceSpendCache {
    async fn write_spend(
        &self,
        key: &str,
        amount: &Json,
        options: WriteOptions,
    ) -> Result<(), AuthCacheError>;
}

#[async_trait]
impl StartupSpendCache for AuthCache<DualCache<LocalMemoryOps>> {
    async fn write_spend(
        &self,
        key: &str,
        amount: &Json,
        options: WriteOptions,
    ) -> Result<(), AuthCacheError> {
        self.async_set(Some(key), amount, options).await
    }
}

pub(super) struct FetcherCache<'store> {
    pub(super) cache: &'store dyn StartupSpendCache,
    pub(super) deadline_seconds: f64,
}

struct RequestCache {
    auth: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
}

#[derive(Debug, Error)]
pub(super) enum FetcherCacheError {
    #[error("the global spend cache value is not a decimal")]
    Number(#[source] serde_json::Error),
    #[error("the global spend cache value could not be serialized")]
    Payload(#[source] serde_json::Error),
    #[error("the global spend integer exceeds the cache range")]
    Wide(#[from] TryFromIntError),
    #[error("writing the global spend cache entry failed")]
    Write(#[from] AuthCacheError),
    #[error(transparent)]
    Deadline(#[from] StoreDeadlineError),
}

fn spend_payload(value: CacheValue) -> Result<Json, FetcherCacheError> {
    if let CacheValue::Text(text) = value {
        let number = Number::from_str(&text).map_err(FetcherCacheError::Number)?;
        if let Some(unsigned) = number.as_u64() {
            let whole = i64::try_from(unsigned)?;
            return Ok(Json::Number(Number::from(whole)));
        }
        return Ok(Json::Number(number));
    }
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(FetcherCacheError::Payload)
}

fn prepare_spend(value: CacheValue, ttl: Ttl) -> Result<(Json, WriteOptions), FetcherCacheError> {
    let payload = spend_payload(value)?;
    let options = WriteOptions {
        ttl: ttl.map(|seconds| WriteTtl { seconds }),
        local_only: false,
        refresh_ttl: false,
    };
    Ok((payload, options))
}

fn spend_text(value: Json) -> Option<CacheValue> {
    match value {
        Json::Number(number) => Some(CacheValue::Text(number.to_string())),
        Json::Text(text) => Some(CacheValue::Text(text)),
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
}

#[async_trait]
impl CacheBackend for RequestCache {
    fn default_ttl(&self) -> i64 {
        BASE_DEFAULT_TTL_SECONDS
    }

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, BackendError> {
        let hit = self.auth.cached(key).await;
        Ok(hit.and_then(spend_text))
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        let (payload, options) = request_write(key, value, ttl)?;
        let tier = self.auth.tier(key);
        tier.async_set(Some(key), &payload, options).await;
        Ok(())
    }
}

fn request_write(
    key: &str,
    value: CacheValue,
    ttl: Ttl,
) -> Result<(Json, CacheOptions), BackendError> {
    let (payload, options) = prepare_spend(value, ttl).map_err(|source| {
        tracing::debug!(error = %source, "invalid request spend");
        BackendError::NotNumeric {
            key: key.to_owned(),
        }
    })?;
    Ok((payload, options.cache_options()))
}

#[async_trait]
impl AsyncCacheProtocol for FetcherCache<'_> {
    type Error = FetcherCacheError;

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, Self::Error> {
        let read = self.cache.cached(key);
        let hit = within_deadline("global spend cache read", self.deadline_seconds, read).await?;
        Ok(hit.and_then(spend_text))
    }

    async fn async_set_cache(
        &self,
        key: &str,
        value: CacheValue,
        ttl: Ttl,
    ) -> Result<(), Self::Error> {
        let (payload, options) = prepare_spend(value, ttl)?;
        let write = self.cache.write_spend(key, &payload, options);
        within_deadline("global spend cache write", self.deadline_seconds, write)
            .await?
            .map_err(FetcherCacheError::Write)
    }
}

impl DatabaseGlobalSpend {
    #[must_use]
    pub fn new<Build>(cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>, build: Build) -> Self
    where
        Build: FnOnce(Arc<dyn CacheBackend>) -> GlobalSpendFetcher,
    {
        let requests = RequestCache {
            auth: Arc::clone(&cache),
        };
        Self {
            fetcher: Arc::new(build(Arc::new(requests))),
            cache,
        }
    }

    pub(super) async fn fetch_rows(&self, cache: &dyn StartupSpendCache) -> Result<(), PortError> {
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
        let startup = FetcherCache {
            cache,
            deadline_seconds: fetcher.default_deadline_seconds,
        };
        let _loaded = fetcher
            .coordinator
            .get_or_load(GLOBAL_PROXY_SPEND_CACHE_KEY, &startup, load)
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
        self.fetch_rows(self.cache.as_ref()).await
    }
}
