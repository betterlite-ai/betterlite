use crate::worker_heartbeat::{HeartbeatDatabase, HeartbeatFuture, PostgresDatabase};
use std::error::Error as StdError;
use std::io::{Error as IoError, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use deadpool_postgres::{BuildError, Client, Manager, Pool, PoolError};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout as time_limit;

use crate::database_faults::native::{NativeFault, classify_sqlstate, is_native_transport_error};
use crate::database_reencryption::MigrationError;
use crate::database_tls::options::{ConnectionOptionsError, native_connection_options};
use crate::postgres_store::{diagnostics::PoolFailure, errors::DbError, session::PostgresStore};

use super::handle::{PoolFuture, PoolHandle, PoolProvider, PoolTransport};
use super::{access::RefreshTrigger, generation::PoolGeneration};

#[derive(Debug, thiserror::Error)]
pub enum NativePoolError {
    #[error("the database connection options are invalid")]
    Options {
        #[source]
        source: ConnectionOptionsError,
    },
    #[error("the database pool could not be built")]
    Build {
        #[source]
        source: BuildError,
    },
    #[error("the database connection could not be opened")]
    Open {
        #[source]
        source: PoolError,
    },
    #[error("the database connection timed out")]
    Timeout,
    #[error("the database query failed")]
    Query {
        #[source]
        source: tokio_postgres::Error,
    },
}

impl NativePoolError {
    #[must_use]
    pub fn is_connection_failure(&self) -> bool {
        match self {
            Self::Options { .. } | Self::Build { .. } => false,
            Self::Open { source } => pool_transport(source),
            Self::Timeout => true,
            Self::Query { source } => postgres_transport(source),
        }
    }
}

pub enum DatabaseFailureRef<'failure> {
    Session(&'failure DbError),
    Migration(&'failure MigrationError),
}

impl DatabaseFailureRef<'_> {
    #[must_use]
    pub fn is_transport_error(&self) -> bool {
        // The shared driver classifier also accepts certificate rejection as a connection failure.
        match self {
            Self::Session(DbError::Pool { source })
            | Self::Migration(MigrationError::Connect(source)) => pool_transport(&source.driver),
            Self::Session(DbError::Backend { source }) => postgres_transport(&source.driver),
            Self::Session(error) => is_native_transport_error(error),
            Self::Migration(error) => {
                // Reads, writes and invalid rows expose the driver directly as their source.
                let driver = error.source().and_then(|cause| cause.downcast_ref());
                driver.is_some_and(postgres_transport)
            }
        }
    }
}

// Reuses the session-acquisition failure as a migration cause when it is a transport error.
pub fn migration_from_session_error(error: DbError) -> Result<MigrationError, DbError> {
    if !DatabaseFailureRef::Session(&error).is_transport_error() {
        return Err(error);
    }
    let driver = match error {
        DbError::NoDbConnected => PoolError::Closed,
        DbError::Pool { source } => source.driver,
        DbError::Backend { source } | DbError::SqlState { source, .. } => {
            PoolError::Backend(source.driver)
        }
        other @ (DbError::InvalidRecord { .. }
        | DbError::CreateNull
        | DbError::UniqueViolation { .. }) => return Err(other),
    };
    Ok(MigrationError::Connect(PoolFailure { driver }))
}

fn pool_transport(error: &PoolError) -> bool {
    match error {
        PoolError::Timeout(_) | PoolError::Closed => true,
        PoolError::Backend(driver) => postgres_transport(driver),
        PoolError::NoRuntimeSpecified | PoolError::PostCreateHook(_) => false,
    }
}

fn postgres_transport(error: &tokio_postgres::Error) -> bool {
    if let Some(code) = error.code() {
        return classify_sqlstate(code) == NativeFault::ConnectionUnavailable;
    }
    error.is_closed() || is_io_transport(error)
}

fn is_io_transport(error: &tokio_postgres::Error) -> bool {
    let mut current = error.source();
    while let Some(source) = current {
        if let Some(io) = source.downcast_ref::<IoError>() {
            return matches!(
                io.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
                    | ErrorKind::TimedOut
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::HostUnreachable
                    | ErrorKind::NetworkDown
            );
        }
        current = source.source();
    }
    false
}

pub struct NativePool {
    pub(crate) pool: Pool,
    pub(crate) connected: AtomicBool,
}

impl NativePool {
    // Checkout and SQL share a deadline. Each beat can acquire a new session after an outage.
    fn beat<'db, T, F, Fut>(&'db self, run: F) -> HeartbeatFuture<'db, T, NativePoolError>
    where
        F: FnOnce(PostgresDatabase<Client>) -> Fut + Send + 'db,
        Fut: Future<Output = Result<T, tokio_postgres::Error>> + Send + 'db,
    {
        Box::pin(async move {
            let beat = async move {
                let client = self.session().await?;
                run(PostgresDatabase { client })
                    .await
                    .map_err(|source| NativePoolError::Query { source })
            };
            time_limit(Duration::from_secs(5), beat)
                .await
                .map_err(|_elapsed| NativePoolError::Timeout)?
        })
    }
    #[must_use]
    pub fn store(&self) -> PostgresStore {
        PostgresStore {
            pool: Some(self.pool.clone()),
        }
    }

    pub async fn session(&self) -> Result<Client, NativePoolError> {
        self.pool
            .get()
            .await
            .map_err(|source| NativePoolError::Open { source })
    }
}

impl PoolHandle for NativePool {
    type Error = NativePoolError;

    fn connect(&self, timeout: Option<Duration>) -> PoolFuture<'_, (), Self::Error> {
        Box::pin(async move {
            match timeout {
                Some(limit) => {
                    let _client = time_limit(limit, self.pool.get())
                        .await
                        .map_err(|_elapsed| NativePoolError::Timeout)?
                        .map_err(|source| NativePoolError::Open { source })?;
                }
                None => {
                    let _client = self
                        .pool
                        .get()
                        .await
                        .map_err(|source| NativePoolError::Open { source })?;
                }
            }
            self.connected.store(true, Ordering::SeqCst);
            Ok(())
        })
    }

    fn close(&self) {
        self.pool.close();
        self.connected.store(false, Ordering::SeqCst);
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn query<'borrowed>(
        &'borrowed self,
        sql: &'borrowed str,
    ) -> PoolFuture<'borrowed, u64, Self::Error> {
        Box::pin(async move {
            let client = self
                .pool
                .get()
                .await
                .map_err(|source| NativePoolError::Open { source })?;
            client
                .execute(sql, &[])
                .await
                .map_err(|source| NativePoolError::Query { source })
        })
    }
}

pub struct NativePoolProvider;

impl PoolProvider for NativePoolProvider {
    type Handle = NativePool;
    type Error = NativePoolError;

    fn build(
        &self,
        url: &SecretString,
        transport: Option<&PoolTransport>,
    ) -> Result<NativePool, NativePoolError> {
        let options = native_connection_options(url.expose_secret())
            .map_err(|source| NativePoolError::Options { source })?;
        let manager = Manager::new(options.config, options.tls);
        let mut builder = Pool::builder(manager);
        if let Some(supplied) = transport
            && let Some(max_size) = supplied.max_size
        {
            builder = builder.max_size(max_size);
        }
        let pool = builder
            .build()
            .map_err(|source| NativePoolError::Build { source })?;
        Ok(NativePool {
            pool,
            connected: AtomicBool::new(false),
        })
    }
}

impl HeartbeatDatabase for NativePool {
    type Error = NativePoolError;
    fn upsert<'db>(
        &'db self,
        worker: &'db str,
        host: &'db str,
    ) -> HeartbeatFuture<'db, (), Self::Error> {
        self.beat(move |db| async move { db.upsert(worker, host).await })
    }
    fn prune(&self, seconds: f64) -> HeartbeatFuture<'_, (), Self::Error> {
        self.beat(move |db| async move { db.prune(seconds).await })
    }
    fn deregister<'db>(&'db self, worker: &'db str) -> HeartbeatFuture<'db, (), Self::Error> {
        self.beat(move |db| async move { db.deregister(worker).await })
    }
    fn count_live_workers(
        &self,
        seconds: f64,
    ) -> HeartbeatFuture<'_, Vec<Option<i32>>, Self::Error> {
        self.beat(move |db| async move { db.count_live_workers(seconds).await })
    }
}

#[must_use]
pub fn recovery_pool<T: RefreshTrigger, C: StdError + Send + Sync + 'static>(
    generation: &PoolGeneration<NativePoolProvider, T, C>,
    expected: Option<u64>,
) -> Option<Pool> {
    let _guard = generation.replacement_lock.try_lock().ok()?;
    let observed = generation.observe();
    let pool = observed.handle?;
    (Some(observed.generation) == expected).then(|| pool.pool.clone())
}
