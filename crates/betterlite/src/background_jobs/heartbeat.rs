use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::worker_heartbeat::{
    HeartbeatDatabase, HeartbeatFuture, HostnameError, PostgresDatabase, ProxyWorkerHeartbeat,
    WorkerIdentity,
};
use deadpool_postgres::{Client, Transaction};
use tokio::time::error::Elapsed;
use tokio::time::timeout;
use tokio_postgres::IsolationLevel;

use crate::background_jobs::ports::WorkerHeartbeat;
use crate::deployment_sync::ports::DatabaseHandle;

pub(crate) const IO_LIMIT: Duration = Duration::from_secs(5);
// The waiting client allows PostgreSQL's ten-second statement deadline to expire first.
const COMMIT_WAIT: Duration = Duration::from_secs(11);
const WORKER_LOCK: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('betterlite:worker-heartbeat:' || $1::text, 0))";

// A checkout with an interrupted transaction must never return to the pool.
struct Pending(Option<Client>);

impl Pending {
    async fn begin(
        &mut self,
        store: &PostgresStore,
    ) -> Result<PostgresDatabase<Transaction<'_>>, DbError> {
        let client = self.0.insert(store.session().await?);
        let transaction = client
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await
            .map_err(backend)?;
        // The server deadline stays on this transaction even through a transaction pooler.
        transaction
            .batch_execute("SET LOCAL statement_timeout = '10s'")
            .await
            .map_err(backend)?;
        Ok(PostgresDatabase {
            client: transaction,
        })
    }
}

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

struct Worker<'identity> {
    worker_id: &'identity str,
    hostname: &'identity str,
}

enum Statement<'args> {
    Upsert(&'args Worker<'args>),
    Prune(f64),
    Count(f64),
}

impl Statement<'_> {
    async fn commit(
        self,
        database: PostgresDatabase<Transaction<'_>>,
    ) -> Result<Vec<Option<i32>>, DbError> {
        let rows = match self {
            Self::Upsert(worker) => {
                database
                    .upsert(worker.worker_id, worker.hostname)
                    .await
                    .map_err(backend)?;
                // Only an upsert that has responded can advance to the guarded commit.
                database
                    .client
                    .query_one(WORKER_LOCK, &[&worker.worker_id])
                    .await
                    .map_err(backend)?;
                // COMMIT disables statement_timeout before firing deferred triggers.
                database
                    .client
                    .batch_execute("SET CONSTRAINTS ALL IMMEDIATE")
                    .await
                    .map(|()| Vec::new())
            }
            Self::Prune(seconds) => database.prune(seconds).await.map(|()| Vec::new()),
            Self::Count(seconds) => database.count_live_workers(seconds).await,
        }
        .map_err(backend)?;
        // A write that times out before its response cannot reach this commit.
        database.client.commit().await.map_err(backend)?;
        Ok(rows)
    }
}

struct HeartbeatStore<'database>(&'database PostgresStore);

impl HeartbeatStore<'_> {
    async fn run(&self, statement: Statement<'_>) -> Result<Vec<Option<i32>>, HeartbeatError> {
        let mut pending = Pending(None);
        let rows = timeout(IO_LIMIT, async {
            let database = pending.begin(self.0).await?;
            statement.commit(database).await
        })
        .await??;
        pending.0 = None;
        Ok(rows)
    }

    async fn remove(&self, worker: &str) -> Result<(), HeartbeatError> {
        let mut pending = Pending(None);
        let database = timeout(IO_LIMIT, pending.begin(self.0)).await??;
        // COMMIT can still be running after the writer's client deadline.
        timeout(
            COMMIT_WAIT,
            database.client.query_one(WORKER_LOCK, &[&worker]),
        )
        .await?
        .map_err(backend)?;
        // DELETE takes a new Read Committed snapshot after the previous writer releases its lock.
        timeout(IO_LIMIT, async move {
            database.deregister(worker).await?;
            database.client.commit().await
        })
        .await?
        .map_err(backend)?;
        pending.0 = None;
        Ok(())
    }
}

impl HeartbeatDatabase for HeartbeatStore<'_> {
    type Error = HeartbeatError;

    fn upsert<'db>(
        &'db self,
        worker_id: &'db str,
        hostname: &'db str,
    ) -> HeartbeatFuture<'db, (), Self::Error> {
        Box::pin(async move {
            let identity = Worker {
                worker_id,
                hostname,
            };
            self.run(Statement::Upsert(&identity)).await.map(drop)
        })
    }

    fn prune(&self, retention_seconds: f64) -> HeartbeatFuture<'_, (), Self::Error> {
        Box::pin(async move {
            self.run(Statement::Prune(retention_seconds))
                .await
                .map(drop)
        })
    }

    fn deregister<'db>(&'db self, worker_id: &'db str) -> HeartbeatFuture<'db, (), Self::Error> {
        Box::pin(self.remove(worker_id))
    }

    fn count_live_workers(
        &self,
        window_seconds: f64,
    ) -> HeartbeatFuture<'_, Vec<Option<i32>>, Self::Error> {
        Box::pin(self.run(Statement::Count(window_seconds)))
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
