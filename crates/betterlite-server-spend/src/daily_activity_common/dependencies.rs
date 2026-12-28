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
use betterlite_db::database_replica::stores::RoutedStores;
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

// the repository factory stores its database by value, so it holds prisma_client.db: the writer and the shared read target
pub struct StoreActivityDatabase {
    stores: RoutedStores,
}

// get_daily_activity_prisma_client and get_daily_activity_repository: the handle is only checked for presence, the factory builds the repository over it
pub fn daily_activity_dependencies(
    database: Option<&RoutedStores>,
    history: Arc<SpendLogHistory>,
) -> Result<DailyActivityDependencies, ProxyCheckError> {
    let stores = prisma_client_or_throw(database, CommonProxyErrors::DbNotConnectedError.as_str())?;
    Ok(DailyActivityDependencies {
        database: Arc::clone(&stores.writer),
        repository: daily_activity_repository(
            StoreActivityDatabase {
                stores: stores.clone(),
            },
            PostgresStore::clone(&stores.writer),
            history,
        ),
    })
}

// a session only fails before a row is decoded, so its InvalidRecord carries Infallible; no test reaches it without a pool
#[cfg_attr(test, mutants::skip)]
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

// every read opens its own pooled sessions in place of Prisma's client binding; one macro keeps the five forwarders from becoming copies
macro_rules! session_operation {
    ($name:ident($($argument:ident: $type:ty),*) -> $result:ty) => {
        fn $name<'database>(
            &'database self,
            $($argument: $type,)*
        ) -> DatabaseFuture<'database, $result> {
            Box::pin(async move {
                let (writer, reader) = self.stores.sessions().await.map_err(session_error)?;
                let database = PostgresDailyActivityDatabase {
                    writer: &writer,
                    reader: reader.as_ref(),
                };
                database.$name($($argument),*).await
            })
        }
    };
}

impl DailyActivityDatabase for StoreActivityDatabase {
    session_operation!(query_raw(query: &'database SqlQuery) -> Option<Vec<DatabaseRow>>);
    session_operation!(active_tokens(tokens: &'database [String]) -> Vec<VerificationTokenRow>);
    session_operation!(
        deleted_tokens(tokens: &'database [String]) -> Vec<DeletedVerificationTokenRow>
    );
    session_operation!(
        count_daily(table: DailyActivityTable, predicate: &'database SqlQuery) -> i64
    );
    session_operation!(find_daily(
        table: DailyActivityTable,
        predicate: &'database SqlQuery,
        skip: i64,
        take: i64
    ) -> Vec<DailyActivityRow>);
}
