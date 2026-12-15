use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::future::ready;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::budget_counter::CounterEntityType;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::current_spend::{
    CurrentSpend, CurrentSpendError, SpendQuery, WindowDescriptors,
};
use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::budget_scope::BudgetScope;
use betterlite_auth::model_budget_values::spend_reads::error::SpendReadError;
use betterlite_auth::model_budget_values::spend_reads::{CachedSpend, SpendCache};
use betterlite_auth::model_budget_values::usage_report::{
    ModelBudgetUsage, build_model_max_budget_usage,
};
use betterlite_auth::spend_reads::batch::NoSpendBatch;
use betterlite_auth::spend_reseed::cache::dual::ReseedCacheError;
use betterlite_auth::spend_reseed::production::production_reseed;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use crate::team_limits::durations::ZoneDurations;

const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

#[derive(Debug, thiserror::Error)]
pub enum KeySpendError {
    #[error("the spend counter could not be read")]
    Current(#[from] CurrentSpendError<ReseedCacheError>),
    #[error("the model budget spend could not be read")]
    Model(#[source] SpendReadError<Infallible>),
    #[error("the spend cache could not be built")]
    Cache(#[source] BackendError),
}

// one budget window's counter read: _budget_window_usage's exact get_current_spend arguments
pub struct WindowSpendRequest<'request> {
    pub counter_key: String,
    pub fallback_spend: Decimal,
    pub max_budget: Option<Decimal>,
    pub entity_id: &'request str,
    pub duration: &'request str,
    pub start: Option<Timestamp>,
}

// the two usage reads key info performs; production reaches B2321 and B3005, tests script them
pub trait KeySpend {
    fn window_spend(
        &self,
        request: WindowSpendRequest<'_>,
    ) -> impl Future<Output = Result<Decimal, KeySpendError>> + Send;

    fn model_spend(
        &self,
        api_key_hash: &str,
        model_max_budget: &BTreeMap<String, JsonData>,
    ) -> impl Future<Output = Result<BTreeMap<String, ModelBudgetUsage>, KeySpendError>> + Send;
}

// B2325 reads duration specs in the proxy's default time zone, and the reseed shares that parser
pub struct OwnedDurations {
    pub zones: TimeZoneDatabase,
}

impl DurationParser for OwnedDurations {
    fn seconds(&self, spec: &str, now: DateTime<Utc>) -> Option<i64> {
        DurationParser::seconds(
            &ZoneDurations {
                database: &self.zones,
            },
            spec,
            now,
        )
    }
}

// the production spend reads over the shared spend_counter_cache and the LiteLLM_BudgetWindowSpend floor
pub struct DatabaseSpend {
    store: PostgresStore,
    cache: Arc<DualCache<LocalMemoryOps>>,
    durations: Arc<dyn DurationParser + Send + Sync>,
    tasks: TaskTracker,
}

impl DatabaseSpend {
    pub fn new(
        store: PostgresStore,
        durations: Arc<dyn DurationParser + Send + Sync>,
        tasks: TaskTracker,
    ) -> Result<Self, KeySpendError> {
        let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
        });
        let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock)
            .map_err(KeySpendError::Cache)?;
        let cache = Arc::new(DualCache::new(
            Arc::new(memory),
            None,
            DualCacheSettings {
                default_in_memory_ttl: None,
                default_redis_ttl: None,
                batch_cache_expiry: None,
                max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
                redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
            },
        ));
        Ok(Self {
            store,
            cache,
            durations,
            tasks,
        })
    }
}

impl KeySpend for DatabaseSpend {
    fn window_spend(
        &self,
        request: WindowSpendRequest<'_>,
    ) -> impl Future<Output = Result<Decimal, KeySpendError>> + Send {
        window_spend(self, request)
    }

    fn model_spend(
        &self,
        api_key_hash: &str,
        model_max_budget: &BTreeMap<String, JsonData>,
    ) -> impl Future<Output = Result<BTreeMap<String, ModelBudgetUsage>, KeySpendError>> + Send
    {
        read_model_usage(self, api_key_hash, model_max_budget)
    }
}

async fn window_spend(
    spend: &DatabaseSpend,
    request: WindowSpendRequest<'_>,
) -> Result<Decimal, KeySpendError> {
    let batch = NoSpendBatch;
    let reseed = production_reseed(
        PostgresStore::clone(&spend.store),
        Arc::clone(&spend.durations),
        spend.tasks.clone(),
    );
    let current = CurrentSpend {
        cache: spend.cache.as_ref(),
        batch: &batch,
        reseed: &reseed,
        fail_closed_budget_enforcement: false,
    };
    let entity = CounterEntityType::Key;
    let query = SpendQuery {
        counter_key: &request.counter_key,
        fallback_spend: request.fallback_spend,
        max_budget: request.max_budget,
        window: WindowDescriptors {
            entity_type: Some(&entity),
            entity_id: Some(request.entity_id),
            duration: Some(request.duration),
            start: request.start,
        },
        fallback_authoritative: false,
    };
    current
        .get_current_spend(&query)
        .await
        .map_err(KeySpendError::Current)
}

async fn read_model_usage(
    database: &DatabaseSpend,
    key_hash: &str,
    budgets: &BTreeMap<String, JsonData>,
) -> Result<BTreeMap<String, ModelBudgetUsage>, KeySpendError> {
    let runtime = BudgetRuntime {
        durations: database.durations.as_ref(),
        now: Utc::now(),
    };
    build_model_max_budget_usage(
        BudgetScope::Key,
        Some(key_hash),
        Some(budgets),
        Some(database),
        runtime,
    )
    .await
    .map_err(KeySpendError::Model)
}

impl SpendCache for DatabaseSpend {
    type Error = Infallible;

    fn redis_batch_get(
        &self,
        _keys: &[String],
    ) -> impl Future<Output = Result<Option<BTreeMap<String, CachedSpend>>, Infallible>> + Send
    {
        // the route's cache carries no Redis tier yet, so the memory tier answers every read
        ready(Ok(None))
    }

    async fn memory_batch_get(&self, keys: &[String]) -> Option<Vec<Option<CachedSpend>>> {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            let stored = self.cache.async_get_cache(key, true).await;
            values.push(stored.as_ref().map(cached_spend));
        }
        Some(values)
    }
}

fn cached_spend(value: &Json) -> CachedSpend {
    match value {
        Json::Number(number) => amount_from_text(&number.to_string())
            .map_or(CachedSpend::Unreadable, CachedSpend::Number),
        Json::Text(text) => CachedSpend::Text(text.clone()),
        Json::Bool(_) | Json::Null | Json::List(_) | Json::Object(_) => CachedSpend::Unreadable,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use betterlite_auth::budget_primitives::window_start::DurationParser;
    use betterlite_db::postgres_store::session::PostgresStore;
    use jiff::tz::TimeZoneDatabase;
    use rust_decimal::Decimal;
    use tokio_util::task::TaskTracker;

    use super::{DatabaseSpend, KeySpend as _, OwnedDurations, WindowSpendRequest};

    #[tokio::test]
    async fn window_spend_returns_fallback() {
        let parser: Arc<dyn DurationParser + Send + Sync> = Arc::new(OwnedDurations {
            zones: TimeZoneDatabase::from_env(),
        });
        let spend =
            DatabaseSpend::new(PostgresStore { pool: None }, parser, TaskTracker::new()).unwrap();
        let amount = spend
            .window_spend(WindowSpendRequest {
                counter_key: "spend:user:u1".to_owned(),
                fallback_spend: Decimal::from(4_i32),
                max_budget: None,
                entity_id: "u1",
                duration: "1d",
                start: None,
            })
            .await
            .unwrap();
        assert_eq!(amount, Decimal::from(4_i32));
    }
}
