use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::worker_heartbeat::{
    HostnameError, PostgresDatabase, ProxyWorkerHeartbeat, WorkerIdentity,
};

use deadpool_postgres::Client;
use tokio::time::timeout;

use crate::background_jobs::ports::WorkerHeartbeat;
use crate::deployment_sync::ports::DatabaseHandle;

// An interrupted query must not outlive its checkout on a pooled connection.
struct Pending(Option<Client>);

impl Drop for Pending {
    fn drop(&mut self) {
        drop(self.0.take().map(Client::take));
    }
}

enum HeartbeatOp {
    Beat,
    Deregister,
}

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

    async fn execute(&self, op: HeartbeatOp) -> Result<(), DbError> {
        let mut pending = Pending(None);
        let client = pending.0.insert(self.database.store.session().await?);
        let transaction = client.transaction().await.map_err(backend)?;
        transaction
            .batch_execute("SET LOCAL statement_timeout = '10s'")
            .await
            .map_err(backend)?;
        let database = PostgresDatabase {
            client: transaction,
        };
        match op {
            HeartbeatOp::Beat => self.heartbeat.beat(&database).await,
            HeartbeatOp::Deregister => self.heartbeat.deregister(&database).await,
        }
        database.client.commit().await.map_err(backend)?;
        pending.0 = None;
        Ok(())
    }

    async fn run(&self, op: HeartbeatOp) {
        let action = match op {
            HeartbeatOp::Beat => "write",
            HeartbeatOp::Deregister => "deregister",
        };
        match timeout(Duration::from_secs(5), self.execute(op)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::debug!("Proxy worker heartbeat {action} failed: {error}"),
            Err(error) => tracing::debug!("Proxy worker heartbeat {action} failed: {error}"),
        }
    }
}

#[async_trait]
impl WorkerHeartbeat for PostgresHeartbeat {
    async fn beat(&self) {
        self.run(HeartbeatOp::Beat).await;
    }

    async fn deregister(&self) {
        self.run(HeartbeatOp::Deregister).await;
    }
}
