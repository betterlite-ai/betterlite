use async_trait::async_trait;
use betterlite_db::worker_heartbeat::{
    HostnameError, PostgresDatabase, ProxyWorkerHeartbeat, WorkerIdentity,
};

use crate::background_jobs::ports::WorkerHeartbeat;
use crate::deployment_sync::ports::DatabaseHandle;

// B731's heartbeat over the proxy's pool: every statement is best effort and its failure only reaches the debug log.
pub struct PostgresHeartbeat {
    heartbeat: ProxyWorkerHeartbeat,
    database: DatabaseHandle,
}

impl PostgresHeartbeat {
    pub fn new(
        database: DatabaseHandle,
        worker_id: Option<&str>,
        identity: &dyn WorkerIdentity,
    ) -> Result<Self, HostnameError> {
        Ok(Self {
            heartbeat: ProxyWorkerHeartbeat::new(worker_id, identity)?,
            database,
        })
    }
}

#[async_trait]
impl WorkerHeartbeat for PostgresHeartbeat {
    async fn beat(&self) {
        match self.database.store.session().await {
            Ok(client) => {
                let database = PostgresDatabase { client };
                self.heartbeat.beat(&database).await;
            }
            Err(error) => tracing::debug!("Proxy worker heartbeat write failed: {error}"),
        }
    }

    async fn deregister(&self) {
        match self.database.store.session().await {
            Ok(client) => {
                let database = PostgresDatabase { client };
                self.heartbeat.deregister(&database).await;
            }
            Err(error) => tracing::debug!("Proxy worker heartbeat deregister failed: {error}"),
        }
    }
}
