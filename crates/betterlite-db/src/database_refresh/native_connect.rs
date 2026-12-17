use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use deadpool_postgres::{Connect, Manager, ManagerConfig, PoolError};
use futures_util::TryFutureExt as _;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinHandle;
use tokio::time::timeout as time_limit;
use tokio_postgres::{Client, Config, Error};
use tokio_util::task::TaskTracker;

use crate::database_tls::options::{NativeConnectionOptions, native_connection_options};

use super::handle::PoolFuture;
use super::native::{NativePool, NativePoolError};

// Startup bounds its first sessions by this, and a URL switch holds the recreate gate, so its test connection gets the same limit.
pub const CONNECT_LIMIT: Duration = Duration::from_secs(5);

type SessionFuture<'connector> =
    Pin<Box<dyn Future<Output = Result<(Client, JoinHandle<()>), Error>> + Send + 'connector>>;

// deadpool's Manager keeps the Config it was built with, so each new session reads the options current at that moment instead.
#[derive(Clone)]
pub struct NativeConnector {
    pub(crate) current: Arc<Mutex<Arc<NativeConnectionOptions>>>,
    pub(crate) sessions: TaskTracker,
    refresh_check: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl Connect for NativeConnector {
    fn connect(&self, _built_with: &Config) -> SessionFuture<'_> {
        let options = Arc::clone(&self.current.lock().unwrap_or_else(PoisonError::into_inner));
        let refresh_check = Arc::clone(&self.refresh_check);
        Box::pin(async move {
            let check = refresh_check
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            drop(refresh_check);
            if let Some(check) = check {
                check();
            }
            let (client, connection) = options.config.connect(options.tls.clone()).await?;
            // the session's wrapper aborts this task when deadpool drops the session
            let task = self.sessions.spawn(connection.unwrap_or_else(
                |error| tracing::warn!(target: "deadpool.postgres", "Connection error: {error}"),
            ));
            Ok((client, task))
        })
    }
}

pub(super) fn native_manager(options: NativeConnectionOptions) -> (Manager, NativeConnector) {
    let built_with = options.config.clone();
    let connector = NativeConnector {
        current: Arc::new(Mutex::new(Arc::new(options))),
        sessions: TaskTracker::new(),
        refresh_check: Arc::new(Mutex::new(None)),
    };
    let manager = Manager::from_connect(built_with, connector.clone(), ManagerConfig::default());
    (manager, connector)
}

// The workspace denies multiple_inherent_impl, so the pool's URL switch lives on this trait.
pub trait NativeUrlSwitch: Send + Sync {
    fn switch_url<'pool>(
        &'pool self,
        url: &'pool SecretString,
    ) -> PoolFuture<'pool, (), NativePoolError>;

    fn install_refresh_check(&self, check: Arc<dyn Fn() + Send + Sync>);
}

impl NativeUrlSwitch for NativePool {
    fn install_refresh_check(&self, check: Arc<dyn Fn() + Send + Sync>) {
        *self
            .connector
            .refresh_check
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(check);
    }

    fn switch_url<'pool>(
        &'pool self,
        url: &'pool SecretString,
    ) -> PoolFuture<'pool, (), NativePoolError> {
        Box::pin(async move {
            let options = native_connection_options(url.expose_secret())
                .map_err(|source| NativePoolError::Options { source })?;
            // tokio_postgres can't build an Error, so the new URL proves itself here, outside the pool, before any session uses it
            let (client, connection) =
                time_limit(CONNECT_LIMIT, options.config.connect(options.tls.clone()))
                    .await
                    .map_err(|_elapsed| NativePoolError::Timeout)?
                    .map_err(|source| NativePoolError::Open {
                        source: PoolError::Backend(source),
                    })?;
            drop(client);
            drop(connection);
            *self
                .connector
                .current
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Arc::new(options);
            Ok(())
        })
    }
}
