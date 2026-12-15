use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_read::adapter::AuthReadAdapter;
use betterlite_auth::auth_read::repository::RepositoryTable;
use betterlite_auth::auth_read::table::{AuthReadError, AuthReadTable, ReadContext};
use betterlite_auth::auth_resource_grants::postgres::open_grant_rows;
use betterlite_auth::auth_resource_grants::rows::RowError;
use betterlite_auth::auth_tag_budgets::cache::TagBudgetCache;
use betterlite_auth::auth_tag_budgets::rows::tag::TagBudgetTable;
use betterlite_auth::auth_tag_budgets::rows::{BudgetRows, TagBudgetRowsFailure};
use betterlite_db::database_failures::gate::SystemClock;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_rate_limit::identity_descriptors::tag_resolution::resolve_tag_rate_limits;
use betterlite_rate_limit::limiter_records::{TagRateLimit, TagRateLimitResolver};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use crate::state::central_auth_checks::build::tracker;

pub(super) struct HookTagResolver {
    pub(super) database: bool,
    pub(super) tag_cache: Arc<dyn TagBudgetCache>,
    pub(super) rows: Arc<dyn BudgetRows<TagTable>>,
    pub(super) deadline: Duration,
}

#[async_trait]
impl TagRateLimitResolver for HookTagResolver {
    async fn resolve(&self, tag_names: &[String]) -> BTreeMap<String, TagRateLimit> {
        let lookup = resolve_tag_rate_limits(
            tag_names,
            self.database,
            self.tag_cache.as_ref(),
            self.rows.as_ref(),
        );
        match timeout(self.deadline, lookup).await {
            Ok(Ok(limits)) => limits,
            Ok(Err(error)) => {
                tracing::debug!(error = %error, "Error resolving tag rate limits from database");
                BTreeMap::new()
            }
            Err(error) => {
                tracing::debug!(error = %error, "Error resolving tag rate limits from database: timed out");
                BTreeMap::new()
            }
        }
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
            return Err(no_database());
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

fn no_database() -> TagBudgetRowsFailure {
    failing(AuthReadError::Repository(DbError::NoDbConnected))
}
