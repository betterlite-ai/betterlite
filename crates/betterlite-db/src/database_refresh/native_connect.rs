use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use deadpool_postgres::{Connect, Manager, ManagerConfig, PoolError};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinHandle;
use tokio_postgres::{Client, Config, Error};
use tokio_util::task::TaskTracker;

use crate::database_tls::options::{NativeConnectionOptions, native_connection_options};

use super::handle::PoolFuture;
use super::native::{NativePool, NativePoolError};

type SessionFuture<'connector> =
    Pin<Box<dyn Future<Output = Result<(Client, JoinHandle<()>), Error>> + Send + 'connector>>;

// deadpool's Manager keeps the Config it was built with, so each new session reads the options current at that moment instead.
#[derive(Clone)]
pub struct NativeConnector {
    pub(crate) current: Arc<Mutex<Arc<NativeConnectionOptions>>>,
    pub(crate) sessions: TaskTracker,
}

impl Connect for NativeConnector {
    fn connect(&self, _built_with: &Config) -> SessionFuture<'_> {
        let options = Arc::clone(&self.current.lock().unwrap_or_else(PoisonError::into_inner));
        Box::pin(async move {
            let (client, connection) = options.config.connect(options.tls.clone()).await?;
            // the session's wrapper aborts this task when deadpool drops the session
            let task = self.sessions.spawn(async move {
                if let Err(error) = connection.await {
                    tracing::warn!(target: "deadpool.postgres", "Connection error: {error}");
                }
            });
            Ok((client, task))
        })
    }
}

pub(super) fn native_manager(options: NativeConnectionOptions) -> (Manager, NativeConnector) {
    let built_with = options.config.clone();
    let connector = NativeConnector {
        current: Arc::new(Mutex::new(Arc::new(options))),
        sessions: TaskTracker::new(),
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
}

impl NativeUrlSwitch for NativePool {
    fn switch_url<'pool>(
        &'pool self,
        url: &'pool SecretString,
    ) -> PoolFuture<'pool, (), NativePoolError> {
        Box::pin(async move {
            let options = native_connection_options(url.expose_secret())
                .map_err(|source| NativePoolError::Options { source })?;
            // tokio_postgres can't build an Error, so the new URL proves itself here, outside the pool, before any session uses it
            let (client, connection) =
                options
                    .config
                    .connect(options.tls.clone())
                    .await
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
