use std::error::Error as StdError;
use std::io::{Error as IoError, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use deadpool_postgres::{BuildError, Client, Manager, Pool, PoolError};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout as time_limit;
use tokio_postgres::error::SqlState;

use crate::database_faults::native::{NativeFault, classify_sqlstate};
use crate::database_reencryption::MigrationError;
use crate::database_tls::options::{ConnectionOptionsError, native_connection_options};
use crate::postgres_store::diagnostics::PoolFailure;
use crate::postgres_store::errors::DbError;
use crate::postgres_store::session::PostgresStore;

use super::handle::{PoolFuture, PoolHandle, PoolProvider, PoolTransport};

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

#[must_use]
pub fn session_is_transport_error(error: &DbError) -> bool {
    match error {
        DbError::NoDbConnected => true,
        DbError::Pool { source } => pool_transport(&source.driver),
        DbError::Backend { source } => postgres_transport(&source.driver),
        DbError::SqlState { code, .. } => {
            classify_sqlstate(code) == NativeFault::ConnectionUnavailable
        }
        DbError::InvalidRecord { .. } | DbError::CreateNull | DbError::UniqueViolation { .. } => {
            false
        }
    }
}

#[must_use]
pub fn migration_is_transport_error(error: &MigrationError) -> bool {
    match error {
        MigrationError::Read(source) | MigrationError::Write(source) => {
            source.code() == Some(&SqlState::QUERY_CANCELED) || postgres_transport(source)
        }
        MigrationError::InvalidRow { source, .. } => {
            source.as_ref().is_some_and(postgres_transport)
        }
        MigrationError::Connect(source) => pool_transport(&source.driver),
        MigrationError::Decode(_)
        | MigrationError::NotText
        | MigrationError::Encrypt(_)
        | MigrationError::Json(_)
        | MigrationError::Logger(_)
        | MigrationError::Unrebuildable => false,
    }
}

// Reuses the session-acquisition failure as a migration cause when it is a transport error.
pub fn migration_from_session_error(error: DbError) -> Result<MigrationError, DbError> {
    if !session_is_transport_error(&error) {
        return Err(error);
    }
    match error {
        DbError::NoDbConnected => Ok(MigrationError::Connect(PoolFailure {
            driver: PoolError::Closed,
        })),
        DbError::Pool { source } => Ok(MigrationError::Connect(source)),
        DbError::Backend { source } | DbError::SqlState { source, .. } => {
            Ok(MigrationError::Connect(PoolFailure {
                driver: PoolError::Backend(source.driver),
            }))
        }
        DbError::InvalidRecord { source } => Err(DbError::InvalidRecord { source }),
        DbError::CreateNull => Err(DbError::CreateNull),
        DbError::UniqueViolation { constraint, source } => {
            Err(DbError::UniqueViolation { constraint, source })
        }
    }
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
    let mut current: Option<&(dyn StdError + 'static)> = error.source();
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
