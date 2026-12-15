use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCacheError, WriteOptions, WriteTtl};
use betterlite_auth::auth_model_budgets::global_spend::{PROXY_BUDGET_LOOKUP, ProxyBudgetRows};
use betterlite_auth::auth_model_budgets::rows::SpendReadError;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_cache::backend::Ttl;
use betterlite_cache::coordinator::{AsyncCacheProtocol, EventDrivenCacheCoordinator};
use betterlite_cache::dual_cache::{DualCacheError, cache_from_json};
use betterlite_cache::handler::value::to_json;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::database_failures::deadline::{DbLookupError, LookupRequest, bounded_db_lookup};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;
use serde_json::Number;
use thiserror::Error;
use tokio_util::task::TaskTracker;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::startup_checks::spend::GlobalSpendFetch;

pub struct DatabaseGlobalSpend {
    pub database: DatabaseHandle,
    pub cache: Arc<GatewayAuthCache>,
    pub coordinator: EventDrivenCacheCoordinator,
    pub tracker: Arc<DbLookupStallTracker<SystemClock>>,
    pub tasks: TaskTracker,
    pub deadline_seconds: f64,
}

#[derive(Debug, Error)]
enum SpendCacheError {
    #[error("the cached spend value could not be read")]
    Read(#[from] DualCacheError),
    #[error("the cached spend value could not be written")]
    Write(#[from] AuthCacheError),
    #[error("the spend value has no auth cache representation")]
    Unrepresentable,
}

struct GatewaySpendCache<'cache>(&'cache GatewayAuthCache);

#[async_trait]
impl AsyncCacheProtocol for GatewaySpendCache<'_> {
    type Error = SpendCacheError;

    async fn async_get_cache(&self, key: &str) -> Result<Option<CacheValue>, Self::Error> {
        let Some(stored) = self.0.cache.async_get(key, false).await else {
            return Ok(None);
        };
        cache_from_json(&stored)
            .map(Some)
            .map_err(SpendCacheError::Read)
    }

    async fn async_set_cache(
        &self,
        key: &str,
        value: CacheValue,
        ttl: Ttl,
    ) -> Result<(), Self::Error> {
        let stored = cache_value_to_json(&value)?;
        let options = WriteOptions {
            ttl: ttl.map(|seconds| WriteTtl { seconds }),
            local_only: false,
            refresh_ttl: false,
        };
        self.0
            .cache
            .async_set(Some(key), &stored, options)
            .await
            .map_err(SpendCacheError::Write)
    }
}

fn cache_value_to_json(value: &CacheValue) -> Result<Json, SpendCacheError> {
    match value {
        CacheValue::Credential(_) | CacheValue::Bytes(_) => Err(SpendCacheError::Unrepresentable),
        CacheValue::Text(text) => Ok(spend_text_to_json(text)),
        CacheValue::Null
        | CacheValue::Boolean(_)
        | CacheValue::Integer(_)
        | CacheValue::Float(_)
        | CacheValue::Array(_)
        | CacheValue::Object(_) => to_json(value).ok_or(SpendCacheError::Unrepresentable),
    }
}

fn spend_text_to_json(text: &str) -> Json {
    let Ok(amount) = Decimal::from_str(text) else {
        return Json::Text(text.to_owned());
    };
    Number::from_str(&amount.normalize().to_string())
        .map_or_else(|_error| Json::Text(text.to_owned()), Json::Number)
}

impl DatabaseGlobalSpend {
    pub(super) async fn fetch_rows(&self, rows: Arc<dyn ProxyBudgetRows>) -> Result<(), PortError> {
        let lookup = async move { Ok::<_, DbLookupError>(rows.find_proxy_budget().await) };
        let request = LookupRequest {
            name: PROXY_BUDGET_LOOKUP,
            deadline_seconds: None,
            default_deadline_seconds: self.deadline_seconds,
            tracker: self.tracker.as_ref(),
        };
        let tasks = &self.tasks;
        let load = move || async move {
            let spend = bounded_db_lookup(lookup, request, tasks)
                .await
                .map_err(SpendReadError::Deadline)??;
            Ok::<_, SpendReadError>(spend.map_or_else(
                || CacheValue::Null,
                |amount| CacheValue::Text(amount.to_string()),
            ))
        };
        let cache = GatewaySpendCache(self.cache.as_ref());
        let _loaded = self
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
        let concrete = Arc::clone(&self.database.store);
        let rows: Arc<dyn ProxyBudgetRows> = concrete;
        self.fetch_rows(rows).await
    }
}
