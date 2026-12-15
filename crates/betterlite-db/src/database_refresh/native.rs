use crate::worker_heartbeat::{HeartbeatDatabase, HeartbeatFuture, PostgresDatabase};
use std::error::Error as StdError;
use std::io::{Error as IoError, ErrorKind as Kind};
use std::iter::successors;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use deadpool_postgres::{BuildError, Client, Manager, Pool, PoolError};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Instant, timeout as time_limit, timeout_at as time_limit_at};

use crate::auth_reconnect::lock::{ReconnectLock as _, TokioLock};
use crate::database_faults::native::{NativeFault, classify_sqlstate, is_native_transport_error};
use crate::database_reencryption::MigrationError;
use crate::database_tls::options::{ConnectionOptionsError, native_connection_options};
use crate::postgres_store::{diagnostics::PoolFailure, errors::DbError, session::PostgresStore};

use super::handle::{PoolFuture, PoolHandle, PoolProvider, PoolTransport};
use super::native_recreate::{RetirementMark, retirement_hook};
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
        match self {
            Self::Session(DbError::Pool { source }) => pool_transport(&source.driver),
            Self::Session(DbError::Backend { source }) => postgres_transport(&source.driver),
            Self::Session(error) => is_native_transport_error(error),
            Self::Migration(error) => match error {
                MigrationError::Connect(source) => pool_transport(&source.driver),
                MigrationError::Read(source) | MigrationError::Write(source) => {
                    postgres_transport(source)
                }
                MigrationError::InvalidRow { source, .. } => {
                    source.as_ref().is_some_and(postgres_transport)
                }
                MigrationError::Decode(_)
                | MigrationError::NotText
                | MigrationError::Encrypt(_)
                | MigrationError::Json(_)
                | MigrationError::Logger(_)
                | MigrationError::Unrebuildable => false,
            },
        }
    }
}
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
    error.is_closed()
        || successors(error.source(), |&cause| cause.source())
            .find_map(|cause| cause.downcast_ref::<IoError>())
            .is_some_and(|io| {
                matches!(
                    io.kind(),
                    Kind::ConnectionRefused
                        | Kind::ConnectionReset
                        | Kind::ConnectionAborted
                        | Kind::NotConnected
                        | Kind::TimedOut
                        | Kind::BrokenPipe
                        | Kind::UnexpectedEof
                        | Kind::NetworkUnreachable
                        | Kind::HostUnreachable
                        | Kind::NetworkDown
                )
            })
}
pub struct NativePool {
    pub(crate) pool: Pool,
    pub(crate) connected: AtomicBool,
    pub(crate) recreate_gate: TokioLock,
    pub(crate) generation: AtomicU64,
    pub(crate) retired_at: RetirementMark,
}

type BeatFuture<'db, T> = HeartbeatFuture<'db, T, NativePoolError>;
impl NativePool {
    fn beat<'db>(&'db self, statement: Beat<'db>) -> BeatFuture<'db, Vec<Option<i32>>> {
        Box::pin(async move {
            let deadline = Instant::now()
                .checked_add(Duration::from_secs(5))
                .ok_or(NativePoolError::Timeout)?;
            let checkout = time_limit_at(deadline, self.session())
                .await
                .map_err(|_elapsed| NativePoolError::Timeout)??;
            let mut guard = HeartbeatClient(Some(checkout));
            let client = guard.0.as_mut().ok_or(NativePoolError::Timeout)?;
            let outcome = time_limit_at(deadline, async {
                let tx = client.transaction().await?;
                tx.batch_execute("SET LOCAL statement_timeout = '10s'")
                    .await?;
                let db = PostgresDatabase { client: tx };
                let rows = match statement {
                    Beat::Upsert(id, host) => db.upsert(id, host).await.map(|_ok| Vec::new())?,
                    Beat::Prune(seconds) => db.prune(seconds).await.map(|_ok| Vec::new())?,
                    Beat::Deregister(id) => db.deregister(id).await.map(|_ok| Vec::new())?,
                    Beat::Count(seconds) => db.count_live_workers(seconds).await?,
                };
                db.client.commit().await?;
                Ok(rows)
            })
            .await
            .map_err(|_elapsed| NativePoolError::Timeout)?
            .map_err(|source| NativePoolError::Query { source })?;
            guard.0 = None;
            Ok(outcome)
        })
    }
    #[must_use]
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
    pub async fn acquire_recreate_gate(
        &self,
        wait: Option<Duration>,
    ) -> Option<OwnedSemaphorePermit> {
        self.recreate_gate.acquire(wait).await.ok().flatten()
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
        let (retired_at, recycle) = retirement_hook();
        let mut builder = Pool::builder(manager).pre_recycle(recycle);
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
            recreate_gate: TokioLock::default(),
            generation: AtomicU64::new(0),
            retired_at,
        })
    }
}
enum Beat<'hb> {
    Upsert(&'hb str, &'hb str),
    Prune(f64),
    Deregister(&'hb str),
    Count(f64),
}
struct HeartbeatClient(Option<Client>);
impl Drop for HeartbeatClient {
    fn drop(&mut self) {
        drop(self.0.take().map(Client::take));
    }
}
impl HeartbeatDatabase for NativePool {
    type Error = NativePoolError;
    fn upsert<'db>(&'db self, worker_id: &'db str, hostname: &'db str) -> BeatFuture<'db, ()> {
        Box::pin(async move { self.beat(Beat::Upsert(worker_id, hostname)).await.map(drop) })
    }
    fn prune(&self, retention_seconds: f64) -> BeatFuture<'_, ()> {
        Box::pin(async move { self.beat(Beat::Prune(retention_seconds)).await.map(drop) })
    }
    fn deregister<'db>(&'db self, worker_id: &'db str) -> BeatFuture<'db, ()> {
        Box::pin(async move { self.beat(Beat::Deregister(worker_id)).await.map(drop) })
    }
    fn count_live_workers(&self, window_seconds: f64) -> BeatFuture<'_, Vec<Option<i32>>> {
        self.beat(Beat::Count(window_seconds))
    }
}

#[must_use]
pub fn recovery_pool<T, C>(
    generation: &PoolGeneration<NativePoolProvider, T, C>,
    expected: Option<u64>,
) -> Option<Pool>
where
    T: RefreshTrigger,
    C: StdError + Send + Sync + 'static,
{
    let _guard = generation.replacement_lock.try_lock().ok()?;
    let observed = generation.observe();
    let pool = observed.handle?;
    (Some(observed.generation) == expected).then(|| pool.pool.clone())
}
