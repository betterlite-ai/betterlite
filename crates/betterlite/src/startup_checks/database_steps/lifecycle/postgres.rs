use super::{LIFECYCLE_OPERATION_TIMEOUT, LifecycleDatabaseError, ProbeGeneration};
use betterlite_db::auth_reconnect::lock::ReconnectLock as _;
use betterlite_db::auth_reconnect::probe::{
    WriterProbeError, writer_is_read_only as read_only_probe, writer_select_one,
};
use betterlite_db::database_refresh::generation::Observation;
use betterlite_db::database_refresh::handle::PoolHandle as _;
use betterlite_db::database_refresh::native::NativePool;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_views::contracts::{
    ExecuteFuture, QueryFuture, SupportsExecuteRaw, SupportsRawQueries,
};
use betterlite_db::database_views::estimate::SPEND_LOGS_ESTIMATE_SQL;
use betterlite_db::db_lifecycle::health::HealthTarget;
use betterlite_db::db_lifecycle::views::{VIEW_SETUP_GATE_TABLE, ViewCatalog};
use betterlite_db::db_lifecycle::{LifecycleDatabase, LifecycleFuture};
use betterlite_db::postgres_store::diagnostics::{DriverError, PoolFailure};
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::Pool;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::timeout as time_limit;
use tokio_postgres::Client;
use tokio_postgres::error::SqlState;
use tokio_util::sync::CancellationToken;
const GATE_TABLE_PRESENT_SQL: &str = "SELECT to_regclass($1) IS NOT NULL AS present";
const EXISTING_VIEWS_SQL: &str = "SELECT table_name::text AS table_name \
FROM information_schema.views WHERE table_schema = $1 AND table_name::text = ANY($2::text[])";
type StoreOperation<'database, Output> =
    LifecycleFuture<'database, Result<Output, LifecycleDatabaseError>>;
async fn database_operation<Output, Failure, Operation>(
    future: Operation,
) -> Result<Output, LifecycleDatabaseError>
where
    Operation: Future<Output = Result<Output, Failure>> + Send,
    LifecycleDatabaseError: From<Failure>,
{
    time_limit(LIFECYCLE_OPERATION_TIMEOUT, future)
        .await
        .map_err(|_elapsed| LifecycleDatabaseError::Timeout)?
        .map_err(LifecycleDatabaseError::from)
}
fn pool(
    store: &PostgresStore,
    generation: Option<&dyn ProbeGeneration>,
) -> Result<Pool, LifecycleDatabaseError> {
    // An empty generation must not fall back to a potentially retired pool.
    let current = generation.map_or_else(
        || store.pool.clone(),
        |service| service.snapshot().handle?.store().pool,
    );
    current.ok_or(LifecycleDatabaseError::Database {
        source: DbError::NoDbConnected,
    })
}
pub(super) struct ServingPoolGeneration {
    pub(super) pool: Arc<NativePool>,
}

impl ProbeGeneration for ServingPoolGeneration {
    fn snapshot(&self) -> Observation<NativePool> {
        Observation {
            generation: self.pool.generation.load(Ordering::SeqCst),
            handle: Some(Arc::clone(&self.pool)),
            connected: self.pool.is_connected(),
        }
    }

    fn recovery_pool(&self, expected: Option<u64>) -> Option<Pool> {
        if Some(self.pool.generation.load(Ordering::SeqCst)) == expected {
            self.pool.store().pool
        } else {
            None
        }
    }

    fn settle(&self, wait: Duration) -> LifecycleFuture<'_, ()> {
        Box::pin(async move {
            let acquired = self.pool.recreate_gate.acquire(Some(wait)).await;
            let Ok(Some(hold)) = acquired else {
                return;
            };
            drop(hold);
        })
    }
}
#[derive(Clone)]
pub(super) struct PostgresLifecycle {
    pub(super) store: Arc<PostgresStore>,
    pub(super) cancel: CancellationToken,
    pub(super) availability: Arc<Availability>,
    pub(super) serving_pool: Arc<NativePool>,
    pub(super) reader: Option<Arc<PostgresStore>>,
    pub(super) generation: Option<Arc<dyn ProbeGeneration>>,
    pub(super) reader_generation: Option<Arc<dyn ProbeGeneration>>,
    pub(super) probe_timeout: Duration,
}
impl From<WriterProbeError> for LifecycleDatabaseError {
    fn from(error: WriterProbeError) -> Self {
        let source = match error {
            WriterProbeError::Pool { source } => DbError::Pool {
                source: PoolFailure { driver: source },
            },
            WriterProbeError::Query { source } => backend::<Infallible>(source),
        };
        Self::Database { source }
    }
}
impl From<tokio_postgres::Error> for LifecycleDatabaseError {
    fn from(error: tokio_postgres::Error) -> Self {
        let source = DriverError { driver: error };
        match source.driver.code().map(SqlState::code) {
            Some("42P01") => Self::MissingRelation(source),
            Some("42P07" | "42710") => Self::DuplicateRelation(source),
            _ => Self::from(backend::<Infallible>(source.driver)),
        }
    }
}
impl HealthTarget for PostgresLifecycle {
    type Error = LifecycleDatabaseError;
    fn generation(&self) -> u64 {
        self.generation
            .as_ref()
            .map_or(0, |service| service.snapshot().generation)
    }
    fn probe(&self) -> StoreOperation<'_, ()> {
        Box::pin(async move {
            let writer = pool(&self.store, self.generation.as_deref())?;
            self.writer_select(&writer).await
        })
    }
    fn wait_for_replacement(&self, settle: Duration) -> LifecycleFuture<'_, ()> {
        Box::pin(async move {
            if let Some(service) = &self.generation {
                let wait = service.settle(settle);
                let bounded = time_limit(settle, wait);
                let _settled = self.cancel.run_until_cancelled(bounded).await;
            }
        })
    }
}
impl LifecycleDatabase for PostgresLifecycle {
    type Error = LifecycleDatabaseError;
    type Target = Self;
    fn probe_target(&self) -> Self::Target {
        let mut selected = self.clone();
        if let Some(reader) = &self.reader
            && !self.availability.reader_unavailable.load(Ordering::Relaxed)
        {
            selected.store = Arc::clone(reader);
            selected.generation.clone_from(&self.reader_generation);
        }
        selected
    }
    fn writer_is_read_only(&self) -> StoreOperation<'_, bool> {
        Box::pin(async move {
            read_only_probe(&pool(&self.store, self.generation.as_deref())?)
                .await
                .map_err(LifecycleDatabaseError::from)
        })
    }
    fn writer_unavailable(&self) -> bool {
        self.availability.writer_unavailable.load(Ordering::Relaxed)
    }
    fn spend_logs_row_count(&self) -> StoreOperation<'_, Option<i64>> {
        Box::pin(async move {
            let client = database_operation(self.store.session()).await?;
            let row = database_operation(client.query_one(SPEND_LOGS_ESTIMATE_SQL, &[])).await?;
            row.try_get(0).map_err(LifecycleDatabaseError::from)
        })
    }
}
// Both startup and writer recreation must probe the current replica generation.
pub(crate) async fn probe_reader(
    configured: Option<&PostgresStore>,
    generation: Option<&dyn ProbeGeneration>,
    availability: &Availability,
) -> Option<LifecycleDatabaseError> {
    let reader = configured?;
    let failure = match pool(reader, generation) {
        Ok(current) => database_operation(writer_select_one(&current)).await.err(),
        Err(error) => Some(error),
    };
    availability
        .reader_unavailable
        .store(failure.is_some(), Ordering::SeqCst);
    failure
}
pub(crate) fn report_reader_failure(error: &LifecycleDatabaseError) {
    tracing::warn!(
        "Failed to connect to read replica DB: {error}. Falling back to the writer for reads until the reader is reachable."
    );
}
impl SupportsExecuteRaw for PostgresLifecycle {
    type Error = LifecycleDatabaseError;
    fn execute_raw<'db>(&'db self, query: &'db str) -> ExecuteFuture<'db, Self::Error> {
        Box::pin(async move {
            let client = database_operation(self.store.session()).await?;
            database_operation(<Client as SupportsExecuteRaw>::execute_raw(&client, query)).await
        })
    }
}
impl SupportsRawQueries for PostgresLifecycle {
    fn query_raw<'db>(&'db self, query: &'db str) -> QueryFuture<'db, Self::Error> {
        Box::pin(async move {
            let client = database_operation(self.store.session()).await?;
            database_operation(<Client as SupportsRawQueries>::query_raw(&client, query)).await
        })
    }
}
impl ViewCatalog for PostgresLifecycle {
    fn gate_table_present(&self) -> StoreOperation<'_, bool> {
        Box::pin(async move {
            let client = database_operation(self.store.session()).await?;
            let row = database_operation(
                client.query_one(GATE_TABLE_PRESENT_SQL, &[&VIEW_SETUP_GATE_TABLE]),
            )
            .await?;
            row.try_get(0).map_err(LifecycleDatabaseError::from)
        })
    }
    fn existing_views<'borrow>(
        &'borrow self,
        schema: &'borrow str,
        expected: &'borrow [&'borrow str],
    ) -> StoreOperation<'borrow, Vec<String>> {
        Box::pin(async move {
            let client = database_operation(self.store.session()).await?;
            let records =
                database_operation(client.query(EXISTING_VIEWS_SQL, &[&schema, &expected])).await?;
            records
                .into_iter()
                .map(|record| record.try_get(0).map_err(LifecycleDatabaseError::from))
                .collect()
        })
    }
}
impl PostgresLifecycle {
    pub(super) fn writer_pool(&self) -> Result<Pool, LifecycleDatabaseError> {
        self.serving_pool
            .store()
            .pool
            .ok_or(LifecycleDatabaseError::Database {
                source: DbError::NoDbConnected,
            })
    }

    pub(super) async fn writer_select(&self, writer: &Pool) -> Result<(), LifecycleDatabaseError> {
        let query = time_limit(self.probe_timeout, writer_select_one(writer));
        self.cancel
            .run_until_cancelled(query)
            .await
            .ok_or(LifecycleDatabaseError::Timeout)?
            .map_err(|_elapsed| LifecycleDatabaseError::Timeout)?
            .map_err(LifecycleDatabaseError::from)
    }

    pub(super) async fn repair_writer(
        &self,
        expected_generation: Option<u64>,
    ) -> Result<bool, LifecycleDatabaseError> {
        let acquired = self.serving_pool.recreate_gate.acquire(None).await;
        let Ok(Some(hold)) = acquired else {
            return Ok(false);
        };
        let recreated = self
            .serving_pool
            .recreate_locked(expected_generation)
            .await?;
        if !recreated {
            return Ok(false);
        }
        let writer = self.writer_pool()?;
        let read_only = database_operation(read_only_probe(&writer)).await?;
        if read_only {
            return Err(LifecycleDatabaseError::ReadOnly);
        }
        drop(hold);
        Ok(true)
    }
}
mod tests;
