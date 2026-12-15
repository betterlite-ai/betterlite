use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_read::adapter::AuthReadAdapter;
use betterlite_auth::auth_read::repository::RepositoryTable;
use betterlite_auth::auth_read::table::{AuthReadError, AuthReadTable, ReadContext};
use betterlite_auth::auth_resource_grants::postgres::open_grant_rows;
use betterlite_auth::auth_resource_grants::rows::RowError;
use betterlite_auth::auth_tag_budgets::cache::TagBudgetCache;
use betterlite_auth::auth_tag_budgets::rows::tag::TagBudgetTable;
use betterlite_auth::auth_tag_budgets::rows::{BudgetRows, TagBudgetRowsFailure};
use betterlite_config::sections::database_failures::Settings as DatabaseFailuresSettings;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_failures::gate::SystemClock;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError as DatabaseFault, ErrorType};
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_db::postgres_store::errors::DbError as SessionFault;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_rate_limit::identity_descriptors::tag_resolution::resolve_tag_rate_limits;
use betterlite_rate_limit::limiter_records::{TagRateLimit, TagRateLimitResolver};
use tokio_util::task::TaskTracker;

use crate::state::central_auth_checks::build::tracker;

pub(super) struct HookTagResolver {
    pub(super) database: bool,
    pub(super) tag_cache: Arc<dyn TagBudgetCache>,
    pub(super) rows: Arc<dyn BudgetRows<TagTable>>,
}

#[async_trait]
impl TagRateLimitResolver for HookTagResolver {
    async fn resolve(&self, tag_names: &[String]) -> BTreeMap<String, TagRateLimit> {
        let resolved = resolve_tag_rate_limits(
            tag_names,
            self.database,
            self.tag_cache.as_ref(),
            self.rows.as_ref(),
        )
        .await;
        match resolved {
            Ok(limits) => limits,
            Err(error) => {
                tracing::debug!(error = %error, "Error resolving tag rate limits from database");
                BTreeMap::new()
            }
        }
    }
}

type DbClient = deadpool_postgres::Client;
type TagRows = AuthReadTable<RepositoryTable<DbClient, TagBudgetTable>, SystemClock>;

pub(super) struct StoreTagRows {
    pub(super) store: Option<Arc<PostgresStore>>,
}

impl StoreTagRows {
    async fn opened(&self) -> Result<TagRows, TagBudgetRowsFailure> {
        let Some(store) = self.store.as_ref() else {
            return Err(no_database());
        };
        let session = store.session().await.map_err(|error| {
            failing(AuthReadError::Lookup(DbLookupError::Database(
                session_fault(&error),
            )))
        })?;
        Ok(open_grant_rows(
            Arc::new(session),
            TagBudgetTable,
            AuthReadAdapter::Tag,
            read_context(),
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

fn read_context() -> ReadContext<SystemClock> {
    ReadContext {
        default_deadline_seconds: DatabaseFailuresSettings::default().deadline_seconds,
        tracker: Arc::new(tracker()),
        tasks: TaskTracker::new(),
    }
}

fn session_fault(error: &SessionFault) -> DatabaseFault {
    let error_type = if matches!(error, SessionFault::NoDbConnected) {
        ErrorType::NoDbConnection
    } else if is_native_transport_error(error) {
        ErrorType::Connect
    } else {
        ErrorType::Prisma
    };
    DatabaseFault {
        error_type,
        message: error.to_string(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}

fn failing(source: AuthReadError<RowError>) -> TagBudgetRowsFailure {
    TagBudgetRowsFailure {
        source: Box::new(source),
    }
}

fn no_database() -> TagBudgetRowsFailure {
    failing(AuthReadError::Lookup(DbLookupError::Database(
        session_fault(&SessionFault::NoDbConnected),
    )))
}
