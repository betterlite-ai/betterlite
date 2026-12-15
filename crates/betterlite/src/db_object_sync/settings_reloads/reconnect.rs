use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use betterlite_db::database_faults::reconnect::DbReconnect;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use futures_util::future::BoxFuture;
use tokio::time::timeout;

use super::rows::{fault, native_fault};

pub(super) struct PoolReconnect {
    pub(super) store: Arc<PostgresStore>,
}

impl DbReconnect for PoolReconnect {
    fn reconnect_timeout_seconds(&self) -> Option<f64> {
        None
    }

    fn reconnect_lock_timeout_seconds(&self) -> Option<f64> {
        None
    }

    fn attempt_db_reconnect<'client>(
        &'client mut self,
        _reason: &'client str,
        timeout_seconds: f64,
        _lock_timeout_seconds: f64,
    ) -> BoxFuture<'client, Result<bool, DbError>> {
        Box::pin(async move {
            let deadline = Duration::try_from_secs_f64(timeout_seconds)
                .map_err(|source| fault(ErrorType::Other, source.to_string()))?;
            // The caller already serializes reloads. Checkout replaces broken connections in the shared pool.
            let probe = async {
                let session = self
                    .store
                    .session()
                    .await
                    .map_err(|source| native_fault(&source))?;
                session
                    .simple_query("SELECT 1")
                    .await
                    .map_err(|source| native_fault(&backend::<Infallible>(source)))?;
                Ok(true)
            };
            timeout(deadline, probe)
                .await
                .map_err(|source| fault(ErrorType::ConnectTimeout, source.to_string()))?
        })
    }
}
