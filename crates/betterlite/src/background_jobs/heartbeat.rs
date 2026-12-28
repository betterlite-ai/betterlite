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
struct Pending(Option<PostgresDatabase<Client>>);

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(database) = self.0.take() {
            drop(Client::take(database.client));
        }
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
        let client = self.database.store.session().await?;
        let database = pending.0.insert(PostgresDatabase { client });
        // Use autocommit so a failed prune cannot undo the worker's upsert.
        let previous: String = database
            .client
            .query_one("SHOW statement_timeout", &[])
            .await
            .map_err(backend)?
            .try_get(0)
            .map_err(backend)?;
        database
            .client
            .batch_execute("SET statement_timeout = '10s'")
            .await
            .map_err(backend)?;
        match op {
            HeartbeatOp::Beat => self.heartbeat.beat(database).await,
            HeartbeatOp::Deregister => self.heartbeat.deregister(database).await,
        }
        database
            .client
            .query_one(
                "SELECT set_config('statement_timeout', $1, false)",
                &[&previous],
            )
            .await
            .map_err(backend)?;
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
