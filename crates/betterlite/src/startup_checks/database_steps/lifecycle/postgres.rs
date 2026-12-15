use std::convert::Infallible;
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
use tokio::time::timeout as time_limit;

use super::LifecycleDatabaseError;

const LIFECYCLE_OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
const GATE_TABLE_PRESENT_SQL: &str = "SELECT to_regclass($1) IS NOT NULL AS present";
const EXISTING_VIEWS_SQL: &str = "SELECT table_name::text AS table_name \
FROM information_schema.views WHERE table_schema = $1";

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

impl HealthTarget for PostgresLifecycle {
    type Error = LifecycleDatabaseError;

    fn generation(&self) -> u64 {
        0
    }

    fn probe(&self) -> LifecycleFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            let pool = self
                .store
                .pool
                .as_ref()
                .ok_or(LifecycleDatabaseError::Database {
                    source: DbError::NoDbConnected,
                })?;
            match time_limit(LIFECYCLE_OPERATION_TIMEOUT, writer_select_one(pool)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(source)) => Err(LifecycleDatabaseError::Database {
                    source: probe_error(source),
                }),
                Err(_elapsed) => Err(LifecycleDatabaseError::Timeout),
            }
        })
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
        Box::pin(async move {
            let pool = self
                .store
                .pool
                .as_ref()
                .ok_or(LifecycleDatabaseError::Database {
                    source: DbError::NoDbConnected,
                })?;
            match time_limit(LIFECYCLE_OPERATION_TIMEOUT, read_only_probe(pool)).await {
                Ok(Ok(read_only)) => Ok(read_only),
                Ok(Err(source)) => Err(LifecycleDatabaseError::Database {
                    source: probe_error(source),
                }),
                Err(_elapsed) => Err(LifecycleDatabaseError::Timeout),
            }
        })
    }

    fn writer_unavailable(&self) -> bool {
        self.availability.writer_unavailable.load(Ordering::Relaxed)
    }

    fn spend_logs_row_count(&self) -> LifecycleFuture<'_, Result<Option<i64>, Self::Error>> {
        Box::pin(async move {
            let session = time_limit(LIFECYCLE_OPERATION_TIMEOUT, self.store.session())
                .await
                .map_err(|_elapsed| LifecycleDatabaseError::Timeout)??;
            let record = time_limit(
                LIFECYCLE_OPERATION_TIMEOUT,
                session.query_opt(SPEND_LOGS_ESTIMATE_SQL, &[]),
            )
            .await
            .map_err(|_elapsed| LifecycleDatabaseError::Timeout)?
            .map_err(backend::<Infallible>)?;
            let Some(record) = record else {
                return Ok(None);
            };
            let estimate: Option<i64> = record
                .try_get::<_, Option<i64>>(0)
                .map_err(backend::<Infallible>)?;
            Ok(estimate)
        })
    }
}

impl SupportsExecuteRaw for PostgresLifecycle {
    type Error = LifecycleDatabaseError;

    fn execute_raw<'database>(
        &'database self,
        query: &'database str,
    ) -> ExecuteFuture<'database, Self::Error> {
        Box::pin(async move {
            let session = time_limit(LIFECYCLE_OPERATION_TIMEOUT, self.store.session())
                .await
                .map_err(|_elapsed| LifecycleDatabaseError::Timeout)??;
            time_limit(LIFECYCLE_OPERATION_TIMEOUT, session.batch_execute(query))
                .await
                .map_err(|_elapsed| LifecycleDatabaseError::Timeout)?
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
            let session = time_limit(LIFECYCLE_OPERATION_TIMEOUT, self.store.session())
                .await
                .map_err(|_elapsed| LifecycleDatabaseError::Timeout)??;
            let records = time_limit(LIFECYCLE_OPERATION_TIMEOUT, session.query(query, &[]))
                .await
                .map_err(|_elapsed| LifecycleDatabaseError::Timeout)?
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
        Box::pin(async move {
            let session = time_limit(LIFECYCLE_OPERATION_TIMEOUT, self.store.session())
                .await
                .map_err(|_elapsed| LifecycleDatabaseError::Timeout)??;
            let gate = VIEW_SETUP_GATE_TABLE;
            let record = time_limit(
                LIFECYCLE_OPERATION_TIMEOUT,
                session.query_one(GATE_TABLE_PRESENT_SQL, &[&gate]),
            )
            .await
            .map_err(|_elapsed| LifecycleDatabaseError::Timeout)?
            .map_err(backend::<Infallible>)?;
            let present: bool = record
                .try_get::<_, bool>(0)
                .map_err(backend::<Infallible>)?;
            Ok(present)
        })
    }

    fn existing_views<'borrow>(
        &'borrow self,
        schema: &'borrow str,
        expected: &'borrow [&'borrow str],
    ) -> LifecycleFuture<'borrow, Result<Vec<String>, Self::Error>> {
        Box::pin(async move {
            let session = time_limit(LIFECYCLE_OPERATION_TIMEOUT, self.store.session())
                .await
                .map_err(|_elapsed| LifecycleDatabaseError::Timeout)??;
            let records = time_limit(
                LIFECYCLE_OPERATION_TIMEOUT,
                session.query(EXISTING_VIEWS_SQL, &[&schema]),
            )
            .await
            .map_err(|_elapsed| LifecycleDatabaseError::Timeout)?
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
