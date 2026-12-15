use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_db::auth_reconnect::probe::{
    WriterProbeError, writer_is_read_only as read_only_probe, writer_select_one,
};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_views::contracts::{
    ExecuteFuture, QueryFuture, RawRow, SupportsExecuteRaw, SupportsRawQueries,
};
use betterlite_db::database_views::estimate::SPEND_LOGS_ESTIMATE_SQL;
use betterlite_db::db_lifecycle::health::HealthTarget;
use betterlite_db::db_lifecycle::views::{VIEW_SETUP_GATE_TABLE, ViewCatalog};
use betterlite_db::db_lifecycle::{LifecycleDatabase, LifecycleFuture};
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::Pool;
use tokio::time::timeout as time_limit;

use super::LifecycleDatabaseError;

const LIFECYCLE_OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
const GATE_TABLE_PRESENT_SQL: &str = "SELECT to_regclass($1) IS NOT NULL AS present";
const EXISTING_VIEWS_SQL: &str = "SELECT table_name::text AS table_name \
FROM information_schema.views WHERE table_schema = $1";
type StoreOperation<'database, Output> =
    LifecycleFuture<'database, Result<Output, LifecycleDatabaseError>>;
type SpendRowCount<'database> = StoreOperation<'database, Option<i64>>;
type GatePresence<'database> = StoreOperation<'database, bool>;

async fn timed<Output: Send>(
    future: impl Future<Output = Output> + Send,
) -> Result<Output, LifecycleDatabaseError> {
    time_limit(LIFECYCLE_OPERATION_TIMEOUT, future)
        .await
        .map_err(|_elapsed| LifecycleDatabaseError::Timeout)
}

async fn session(
    store: &PostgresStore,
) -> Result<deadpool_postgres::Client, LifecycleDatabaseError> {
    Ok(timed(store.session()).await??)
}

fn pool(store: &PostgresStore) -> Result<&Pool, LifecycleDatabaseError> {
    store.pool.as_ref().ok_or(LifecycleDatabaseError::Database {
        source: DbError::NoDbConnected,
    })
}

async fn database_operation<Output: Send, Error: Send>(
    future: impl Future<Output = Result<Output, Error>> + Send,
) -> Result<Output, LifecycleDatabaseError>
where
    Error: Into<LifecycleDatabaseError>,
{
    match timed(future).await? {
        Ok(output) => Ok(output),
        Err(source) => Err(source.into()),
    }
}

enum LifecycleRecord {
    SpendLogsEstimate,
    GateTablePresence,
}

async fn lifecycle_record(
    store: &PostgresStore,
    query: LifecycleRecord,
) -> Result<Option<tokio_postgres::Row>, LifecycleDatabaseError> {
    let session = session(store).await?;
    match query {
        LifecycleRecord::SpendLogsEstimate => {
            database_operation(session.query_opt(SPEND_LOGS_ESTIMATE_SQL, &[])).await
        }
        LifecycleRecord::GateTablePresence => {
            database_operation(session.query_opt(GATE_TABLE_PRESENT_SQL, &[&VIEW_SETUP_GATE_TABLE]))
                .await
        }
    }
}

fn lifecycle_value<'database, Output: Send + 'database>(
    store: &'database PostgresStore,
    query: LifecycleRecord,
    decode: impl FnOnce(Option<tokio_postgres::Row>) -> Result<Output, LifecycleDatabaseError>
    + Send
    + 'database,
) -> LifecycleFuture<'database, Result<Output, LifecycleDatabaseError>> {
    Box::pin(async move { decode(lifecycle_record(store, query).await?) })
}

fn decode_column<Value>(
    record: tokio_postgres::Row,
    decode: impl FnOnce(tokio_postgres::Row) -> Result<Value, tokio_postgres::Error>,
) -> Result<Value, LifecycleDatabaseError> {
    decode(record)
        .map_err(backend::<Infallible>)
        .map_err(LifecycleDatabaseError::from)
}

fn decode_spend_estimate(
    record: Option<tokio_postgres::Row>,
) -> Result<Option<i64>, LifecycleDatabaseError> {
    record
        .map(|row| decode_column(row, |row| row.try_get::<_, Option<i64>>(0)))
        .transpose()
        .map(Option::flatten)
}

fn decode_gate_presence(
    record: Option<tokio_postgres::Row>,
) -> Result<bool, LifecycleDatabaseError> {
    match record {
        None => Ok(false),
        Some(record) => decode_column(record, |record| record.try_get::<_, bool>(0)),
    }
}

fn spend_logs_row_count<'database>(store: &'database PostgresStore) -> SpendRowCount<'database> {
    lifecycle_value(
        store,
        LifecycleRecord::SpendLogsEstimate,
        decode_spend_estimate,
    )
}

fn gate_table_present<'database>(store: &'database PostgresStore) -> GatePresence<'database> {
    lifecycle_value(
        store,
        LifecycleRecord::GateTablePresence,
        decode_gate_presence,
    )
}

#[derive(Clone)]
pub(super) struct PostgresLifecycle {
    pub(super) store: Arc<PostgresStore>,
    pub(super) availability: Arc<Availability>,
}

fn probe_error(error: WriterProbeError) -> DbError {
    match error {
        WriterProbeError::Pool { source } => DbError::Pool {
            source: PoolFailure { driver: source },
        },
        WriterProbeError::Query { source } => backend::<Infallible>(source),
    }
}

impl From<WriterProbeError> for LifecycleDatabaseError {
    fn from(error: WriterProbeError) -> Self {
        Self::Database {
            source: probe_error(error),
        }
    }
}

impl From<tokio_postgres::Error> for LifecycleDatabaseError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database {
            source: backend::<Infallible>(error),
        }
    }
}

impl HealthTarget for PostgresLifecycle {
    type Error = LifecycleDatabaseError;

    fn generation(&self) -> u64 {
        0
    }

    fn probe(&self) -> LifecycleFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move { database_operation(writer_select_one(pool(&self.store)?)).await })
    }

    fn wait_for_replacement(&self, _settle: Duration) -> LifecycleFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl LifecycleDatabase for PostgresLifecycle {
    type Error = LifecycleDatabaseError;
    type Target = Self;

    fn probe_target(&self) -> Self::Target {
        self.clone()
    }

    fn writer_is_read_only(&self) -> LifecycleFuture<'_, Result<bool, Self::Error>> {
        Box::pin(async move { database_operation(read_only_probe(pool(&self.store)?)).await })
    }

    fn writer_unavailable(&self) -> bool {
        self.availability.writer_unavailable.load(Ordering::Relaxed)
    }

    fn spend_logs_row_count(&self) -> LifecycleFuture<'_, Result<Option<i64>, Self::Error>> {
        spend_logs_row_count(&self.store)
    }
}

impl SupportsExecuteRaw for PostgresLifecycle {
    type Error = LifecycleDatabaseError;

    fn execute_raw<'database>(
        &'database self,
        query: &'database str,
    ) -> ExecuteFuture<'database, Self::Error> {
        Box::pin(async move {
            let session = session(&self.store).await?;
            timed(session.batch_execute(query))
                .await?
                .map_err(backend::<Infallible>)?;
            Ok(())
        })
    }
}

impl SupportsRawQueries for PostgresLifecycle {
    fn query_raw<'database>(
        &'database self,
        query: &'database str,
    ) -> QueryFuture<'database, Self::Error> {
        Box::pin(async move {
            let session = session(&self.store).await?;
            let records = timed(session.query(query, &[]))
                .await?
                .map_err(backend::<Infallible>)?;
            let rows = records
                .iter()
                .map(|record| RawRow {
                    columns: record
                        .columns()
                        .iter()
                        .enumerate()
                        .filter_map(|(index, column)| {
                            let value = record.try_get::<_, Option<i64>>(index).ok()?;
                            Some((column.name().to_owned(), value))
                        })
                        .collect(),
                })
                .collect();
            Ok(rows)
        })
    }
}

impl ViewCatalog for PostgresLifecycle {
    fn gate_table_present(&self) -> LifecycleFuture<'_, Result<bool, Self::Error>> {
        gate_table_present(&self.store)
    }

    fn existing_views<'borrow>(
        &'borrow self,
        schema: &'borrow str,
        expected: &'borrow [&'borrow str],
    ) -> LifecycleFuture<'borrow, Result<Vec<String>, Self::Error>> {
        Box::pin(async move {
            let session = session(&self.store).await?;
            let records = timed(session.query(EXISTING_VIEWS_SQL, &[&schema]))
                .await?
                .map_err(backend::<Infallible>)?;
            let mut names = Vec::new();
            for record in records {
                let name: String = record
                    .try_get::<_, String>(0)
                    .map_err(backend::<Infallible>)?;
                if expected.contains(&name.as_str()) {
                    names.push(name);
                }
            }
            Ok(names)
        })
    }
}

#[cfg(test)]
mod tests;
