use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::worker_heartbeat::{
    HeartbeatDatabase, HeartbeatFuture, HostnameError, PostgresDatabase, ProxyWorkerHeartbeat,
    WorkerIdentity,
};
use deadpool_postgres::Client;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

use crate::background_jobs::ports::WorkerHeartbeat;
use crate::deployment_sync::ports::DatabaseHandle;

// A checkout with an interrupted transaction must never return to the pool.
struct Pending(Option<Client>);

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            drop(Client::take(client));
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum HeartbeatError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Timeout(#[from] Elapsed),
}

enum Statement<'args> {
    Upsert(&'args str, &'args str),
    Prune(f64),
    Deregister(&'args str),
    Count(f64),
}

struct HeartbeatStore<'database>(&'database PostgresStore);

impl HeartbeatStore<'_> {
    async fn execute(&self, statement: Statement<'_>) -> Result<Vec<Option<i32>>, DbError> {
        let mut pending = Pending(None);
        let client = pending.0.insert(self.0.session().await?);
        let transaction = client.transaction().await.map_err(backend)?;
        // The server deadline stays on this transaction even through a transaction pooler.
        transaction
            .batch_execute("SET LOCAL statement_timeout = '10s'")
            .await
            .map_err(backend)?;
        let database = PostgresDatabase {
            client: transaction,
        };
        let rows = match statement {
            Statement::Upsert(worker, host) => {
                database.upsert(worker, host).await.map(|()| Vec::new())
            }
            Statement::Prune(seconds) => database.prune(seconds).await.map(|()| Vec::new()),
            Statement::Deregister(worker) => database.deregister(worker).await.map(|()| Vec::new()),
            Statement::Count(seconds) => database.count_live_workers(seconds).await,
        }
        .map_err(backend)?;
        // A write that times out before its response cannot reach this commit.
        database.client.commit().await.map_err(backend)?;
        pending.0 = None;
        Ok(rows)
    }

    async fn run(&self, statement: Statement<'_>) -> Result<Vec<Option<i32>>, HeartbeatError> {
        timeout(Duration::from_secs(5), self.execute(statement))
            .await?
            .map_err(HeartbeatError::from)
    }
}

impl HeartbeatDatabase for HeartbeatStore<'_> {
    type Error = HeartbeatError;

    fn upsert<'db>(
        &'db self,
        worker: &'db str,
        host: &'db str,
    ) -> HeartbeatFuture<'db, (), Self::Error> {
        Box::pin(async move { self.run(Statement::Upsert(worker, host)).await.map(drop) })
    }

    fn prune(&self, seconds: f64) -> HeartbeatFuture<'_, (), Self::Error> {
        Box::pin(async move { self.run(Statement::Prune(seconds)).await.map(drop) })
    }

    fn deregister<'db>(&'db self, worker: &'db str) -> HeartbeatFuture<'db, (), Self::Error> {
        Box::pin(async move { self.run(Statement::Deregister(worker)).await.map(drop) })
    }

    fn count_live_workers(
        &self,
        seconds: f64,
    ) -> HeartbeatFuture<'_, Vec<Option<i32>>, Self::Error> {
        Box::pin(self.run(Statement::Count(seconds)))
    }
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
}

#[async_trait]
impl WorkerHeartbeat for PostgresHeartbeat {
    async fn beat(&self) {
        self.heartbeat
            .beat(&HeartbeatStore(&self.database.store))
            .await;
    }

    async fn deregister(&self) {
        self.heartbeat
            .deregister(&HeartbeatStore(&self.database.store))
            .await;
    }
}
