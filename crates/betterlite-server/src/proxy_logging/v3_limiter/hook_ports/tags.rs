use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_read::adapter::AuthReadAdapter;
use betterlite_auth::auth_read::repository::RepositoryTable;
use betterlite_auth::auth_read::table::{AuthReadError, AuthReadTable, ReadContext};
use betterlite_auth::auth_resource_grants::postgres::open_grant_rows;
use betterlite_auth::auth_resource_grants::rows::RowError;
use betterlite_auth::auth_tag_budgets::cache::{CachedValue, TagBudgetCache};
use betterlite_auth::auth_tag_budgets::groups::ModelAccessGroupBudget;
use betterlite_auth::auth_tag_budgets::rows::tag::TagBudgetTable;
use betterlite_auth::auth_tag_budgets::rows::{BudgetRows, TagBudgetRowsFailure};
use betterlite_db::database_failures::deadline::{DbLookupDeadlineExceeded, DbLookupError};
use betterlite_db::database_failures::gate::SystemClock;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_rate_limit::identity_descriptors::tag_resolution::resolve_tag_rate_limits;
use betterlite_rate_limit::limiter_records::{TagRateLimit, TagRateLimitResolver};
use tokio::time::{Instant, timeout_at};
use tokio_util::task::TaskTracker;

use crate::state::central_auth_checks::build::tracker;

pub(super) const FALLBACK_DEADLINE: Duration = Duration::from_secs(60);

pub(super) struct HookTagResolver {
    pub(super) database: bool,
    pub(super) tag_cache: Arc<dyn TagBudgetCache>,
    pub(super) rows: Arc<dyn BudgetRows<TagTable>>,
    pub(super) deadline: Duration,
}

#[async_trait]
impl TagRateLimitResolver for HookTagResolver {
    async fn resolve(&self, tag_names: &[String]) -> BTreeMap<String, TagRateLimit> {
        let (deadline, seconds) = tag_deadline(self.deadline);
        let cache = RecordingCache {
            cache: self.tag_cache.as_ref(),
            hits: Mutex::new(BTreeMap::new()),
        };
        let rows = DeadlineRows {
            rows: self.rows.as_ref(),
            deadline,
            seconds,
        };
        let lookup = resolve_tag_rate_limits(tag_names, self.database, &cache, &rows);
        match timeout_at(deadline, lookup).await {
            Ok(Ok(limits)) => limits,
            Ok(Err(error)) => {
                tracing::debug!(error = %error, "Error resolving tag rate limits from database");
                BTreeMap::new()
            }
            Err(_elapsed) => {
                tracing::debug!(
                    deadline_seconds = seconds,
                    "Error resolving tag rate limits from database"
                );
                let hits = cache.hits.lock().unwrap_or_else(PoisonError::into_inner);
                limits_from_tags(&hits)
            }
        }
    }
}

fn tag_deadline(deadline: Duration) -> (Instant, f64) {
    let now = Instant::now();
    if let Some(at) = now.checked_add(deadline) {
        return (at, deadline.as_secs_f64());
    }
    let fallback = now.checked_add(FALLBACK_DEADLINE).unwrap_or(now);
    (fallback, FALLBACK_DEADLINE.as_secs_f64())
}

fn limits_from_tags(tags: &BTreeMap<String, TagTable>) -> BTreeMap<String, TagRateLimit> {
    let mut limits = BTreeMap::new();
    for (name, tag) in tags {
        let Some(budget) = tag.litellm_budget_table.as_ref() else {
            continue;
        };
        if budget.rpm_limit.is_none() && budget.tpm_limit.is_none() {
            continue;
        }
        limits.insert(
            name.clone(),
            TagRateLimit {
                rpm_limit: budget.rpm_limit,
                tpm_limit: budget.tpm_limit,
            },
        );
    }
    limits
}

pub(super) struct RecordingCache<'cache> {
    pub(super) cache: &'cache dyn TagBudgetCache,
    pub(super) hits: Mutex<BTreeMap<String, TagTable>>,
}

#[async_trait]
impl TagBudgetCache for RecordingCache<'_> {
    async fn read_tag(&self, key: &str) -> Result<Option<TagTable>, PayloadError> {
        let cached = self.cache.read_tag(key).await?;
        if let Some(tag) = cached.as_ref() {
            self.hits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(tag.tag_name.clone(), tag.clone());
        }
        Ok(cached)
    }

    async fn read_group(&self, key: &str) -> Result<Option<ModelAccessGroupBudget>, PayloadError> {
        self.cache.read_group(key).await
    }

    async fn read_registry(&self, key: &str) -> Result<Option<Json>, AuthCacheError> {
        self.cache.read_registry(key).await
    }

    async fn write(
        &self,
        key: &str,
        value: CachedValue<'_>,
        ttl: f64,
    ) -> Result<(), AuthCacheError> {
        self.cache.write(key, value, ttl).await
    }

    fn management_ttl(&self) -> f64 {
        self.cache.management_ttl()
    }
}

struct DeadlineRows<'rows> {
    rows: &'rows dyn BudgetRows<TagTable>,
    deadline: Instant,
    seconds: f64,
}

impl DeadlineRows<'_> {
    async fn bounded<Answer, Lookup>(&self, lookup: Lookup) -> Result<Answer, TagBudgetRowsFailure>
    where
        Answer: Send,
        Lookup: Future<Output = Result<Answer, TagBudgetRowsFailure>> + Send,
    {
        match timeout_at(self.deadline, lookup).await {
            Ok(answer) => answer,
            Err(_elapsed) => Err(failing(AuthReadError::Lookup(DbLookupError::Deadline(
                DbLookupDeadlineExceeded {
                    lookup: String::from("tag_budget_rows"),
                    deadline_seconds: self.seconds,
                    cause: None,
                },
            )))),
        }
    }
}

#[async_trait]
impl BudgetRows<TagTable> for DeadlineRows<'_> {
    async fn by_names(&self, names: Vec<String>) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        self.bounded(self.rows.by_names(names)).await
    }

    async fn registry_rows(&self, take: i64) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        self.bounded(self.rows.registry_rows(take)).await
    }
}

type DbClient = deadpool_postgres::Client;
type TagRows = AuthReadTable<RepositoryTable<DbClient, TagBudgetTable>, SystemClock>;

pub(super) struct StoreTagRows {
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) deadline_seconds: f64,
}

impl StoreTagRows {
    async fn opened(&self) -> Result<TagRows, TagBudgetRowsFailure> {
        let Some(store) = self.store.as_ref() else {
            return Err(failing(AuthReadError::Repository(DbError::NoDbConnected)));
        };
        let session = store
            .session()
            .await
            .map_err(|error| failing(AuthReadError::Repository(widen(error))))?;
        Ok(open_grant_rows(
            Arc::new(session),
            TagBudgetTable,
            AuthReadAdapter::Tag,
            read_context(self.deadline_seconds),
        ))
    }
}

#[async_trait]
impl BudgetRows<TagTable> for StoreTagRows {
    async fn by_names(&self, names: Vec<String>) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        let rows = self.opened().await?;
        rows.by_names(names).await
    }

    async fn registry_rows(&self, take: i64) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        let rows = self.opened().await?;
        rows.registry_rows(take).await
    }
}

fn read_context(deadline_seconds: f64) -> ReadContext<SystemClock> {
    ReadContext {
        default_deadline_seconds: deadline_seconds,
        tracker: Arc::new(tracker()),
        tasks: TaskTracker::new(),
    }
}

fn widen(error: DbError) -> DbError<RowError> {
    match error {
        DbError::NoDbConnected => DbError::NoDbConnected,
        DbError::Pool { source } => DbError::Pool { source },
        DbError::Backend { source } => DbError::Backend { source },
        DbError::InvalidRecord { source } => match source {},
        DbError::CreateNull => DbError::CreateNull,
        DbError::UniqueViolation { constraint, source } => {
            DbError::UniqueViolation { constraint, source }
        }
        DbError::SqlState {
            code,
            constraint,
            source,
        } => DbError::SqlState {
            code,
            constraint,
            source,
        },
    }
}

fn failing(source: AuthReadError<RowError>) -> TagBudgetRowsFailure {
    TagBudgetRowsFailure {
        source: Box::new(source),
    }
}
