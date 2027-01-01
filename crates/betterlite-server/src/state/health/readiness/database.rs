use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::database_faults::reconnect::DbReconnect as _;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::database_refresh::native::{DatabaseFailureRef, NativePoolError};
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::worker_heartbeat::{PostgresDatabase, count_live_proxy_workers};
use tokio::time::timeout;

use crate::health_readiness::db_readiness::DatabaseProbe;
use crate::state::shared::Shared;

pub(in crate::state::health) struct Database {
    store: Option<Arc<PostgresStore>>,
    reconnect: Option<Arc<ServingReconnect>>,
}

impl From<&Shared> for Database {
    fn from(shared: &Shared) -> Self {
        Self {
            store: shared.db.as_ref().map(Arc::clone),
            reconnect: shared.db_reconnect.as_ref().map(Arc::clone),
        }
    }
}

#[async_trait]
impl DatabaseProbe for Database {
    fn configured(&self) -> bool {
        self.store
            .as_ref()
            .is_some_and(|store| store.pool.is_some())
    }

    async fn health_check(&self) -> Result<(), DbError> {
        let Some(store) = &self.store else {
            return Err(db_error(ErrorType::NoDbConnection, "No DB Connected"));
        };
        let client = store.session().await.map_err(|error| {
            let transport = DatabaseFailureRef::Session(&error).is_transport_error();
            db_error(transport_error(transport), &error.to_string())
        })?;
        client.simple_query("SELECT 1").await.map_err(|source| {
            let message = source.to_string();
            let transport = NativePoolError::Query { source }.is_connection_failure();
            db_error(transport_error(transport), &message)
        })?;
        Ok(())
    }

    async fn attempt_reconnect(
        &self,
        reason: &str,
        timeout_seconds: f64,
        lock_timeout_seconds: f64,
    ) -> Result<bool, DbError> {
        let Some(mut reconnect) = self.reconnect.as_ref().map(Arc::clone) else {
            return Ok(false);
        };
        reconnect
            .attempt_db_reconnect(reason, timeout_seconds, lock_timeout_seconds)
            .await
    }

    async fn live_worker_count(&self) -> Option<u32> {
        timeout(Duration::from_secs(10), async {
            let client = self.store.as_ref()?.session().await.ok()?;
            let database = PostgresDatabase { client };
            count_live_proxy_workers(WriterPinnedClient::Writer(&database))
                .await
                .and_then(|count| u32::try_from(count).ok())
        })
        .await
        .ok()
        .flatten()
    }
}

const fn transport_error(transport: bool) -> ErrorType {
    if transport {
        ErrorType::Connect
    } else {
        ErrorType::Other
    }
}

fn db_error(error_type: ErrorType, message: &str) -> DbError {
    DbError {
        error_type,
        message: message.to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}
