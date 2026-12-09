use std::sync::Arc;

use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::daily_activity_contracts::{DailyActivityRow, SqlQuery};
use betterlite_db::daily_activity_repository::DailyActivityRepository;
use betterlite_db::daily_activity_repository::database::{
    DailyActivityDatabase, DatabaseFuture, PostgresDailyActivityDatabase,
};
use betterlite_db::daily_activity_repository::rows::records::{
    DeletedVerificationTokenRow, VerificationTokenRow,
};
use betterlite_db::daily_activity_repository::rows::{DatabaseRow, RowError};
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::proxy_helpers::checks::{ProxyCheckError, prisma_client_or_throw};
use chrono::{DateTime, Utc};

use crate::daily_activity::recovery::reads::ProxyDailyActivityReads;
use crate::daily_activity::recovery::repository::daily_activity_repository;

pub struct DailyActivityDependencies {
    pub database: Arc<PostgresStore>,
    pub repository: DailyActivityRepository<
        StoreActivityDatabase,
        ProxyDailyActivityReads,
        fn() -> DateTime<Utc>,
    >,
}

// the repository factory stores its database by value, so the store it reads through is the one main resolved
pub struct StoreActivityDatabase {
    store: Arc<PostgresStore>,
}

// get_daily_activity_prisma_client and get_daily_activity_repository: the handle is only checked for presence, the factory builds the repository over it
pub fn daily_activity_dependencies(
    database: Option<Arc<PostgresStore>>,
    store: PostgresStore,
    history: Arc<SpendLogHistory>,
) -> Result<DailyActivityDependencies, ProxyCheckError> {
    let database = prisma_client_or_throw(
        database.as_ref(),
        CommonProxyErrors::DbNotConnectedError.as_str(),
    )?;
    let session_store = store.clone();
    Ok(DailyActivityDependencies {
        database: Arc::clone(database),
        repository: daily_activity_repository(
            StoreActivityDatabase {
                store: Arc::new(session_store),
            },
            store,
            history,
        ),
    })
}

// a session only fails before a row is decoded, so its InvalidRecord carries Infallible
fn session_error(error: DbError) -> DbError<RowError> {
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

impl DailyActivityDatabase for StoreActivityDatabase {
    fn query_raw<'database>(
        &'database self,
        query: &'database SqlQuery,
    ) -> DatabaseFuture<'database, Option<Vec<DatabaseRow>>> {
        Box::pin(async move {
            let session = self.store.session().await.map_err(session_error)?;
            let database = PostgresDailyActivityDatabase {
                writer: &session,
                reader: None,
            };
            database.query_raw(query).await
        })
    }

    fn active_tokens<'database>(
        &'database self,
        tokens: &'database [String],
    ) -> DatabaseFuture<'database, Vec<VerificationTokenRow>> {
        Box::pin(async move {
            let session = self.store.session().await.map_err(session_error)?;
            let database = PostgresDailyActivityDatabase {
                writer: &session,
                reader: None,
            };
            database.active_tokens(tokens).await
        })
    }

    fn deleted_tokens<'database>(
        &'database self,
        tokens: &'database [String],
    ) -> DatabaseFuture<'database, Vec<DeletedVerificationTokenRow>> {
        Box::pin(async move {
            let session = self.store.session().await.map_err(session_error)?;
            let database = PostgresDailyActivityDatabase {
                writer: &session,
                reader: None,
            };
            database.deleted_tokens(tokens).await
        })
    }

    fn count_daily<'database>(
        &'database self,
        table: DailyActivityTable,
        predicate: &'database SqlQuery,
    ) -> DatabaseFuture<'database, i64> {
        Box::pin(async move {
            let session = self.store.session().await.map_err(session_error)?;
            let database = PostgresDailyActivityDatabase {
                writer: &session,
                reader: None,
            };
            database.count_daily(table, predicate).await
        })
    }

    fn find_daily<'database>(
        &'database self,
        table: DailyActivityTable,
        predicate: &'database SqlQuery,
        skip: i64,
        take: i64,
    ) -> DatabaseFuture<'database, Vec<DailyActivityRow>> {
        Box::pin(async move {
            let session = self.store.session().await.map_err(session_error)?;
            let database = PostgresDailyActivityDatabase {
                writer: &session,
                reader: None,
            };
            database.find_daily(table, predicate, skip, take).await
        })
    }
}
