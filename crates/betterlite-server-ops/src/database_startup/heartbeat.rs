use std::sync::Arc;
use std::time::Duration;

use betterlite_db::database_refresh::native::{NativePool, NativePoolError};
use betterlite_db::worker_heartbeat::{
    HEARTBEAT_INTERVAL_SECONDS, HeartbeatDatabase, HeartbeatFuture, PostgresDatabase,
    ProxyWorkerHeartbeat,
};
use deadpool_postgres::Client;
use futures_util::future::{Either, select};
use tokio::sync::Notify;
use tokio::task::{JoinError, JoinSet};
use tokio::time::{sleep, timeout};

const HEARTBEAT_CALL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum PooledHeartbeatError {
    #[error("the heartbeat database session could not be checked out")]
    Checkout {
        #[source]
        source: NativePoolError,
    },
    #[error("the heartbeat database query failed")]
    Query {
        #[source]
        source: tokio_postgres::Error,
    },
    #[error("the heartbeat database operation timed out")]
    Timeout,
}

pub struct PooledHeartbeat {
    pub(crate) pool: Arc<NativePool>,
}

impl PooledHeartbeat {
    async fn database(&self) -> Result<PostgresDatabase<Client>, PooledHeartbeatError> {
        let checkout = timeout(HEARTBEAT_CALL_TIMEOUT, self.pool.session());
        let client = checkout
            .await
            .map_err(|_elapsed| PooledHeartbeatError::Checkout {
                source: NativePoolError::Timeout,
            })?
            .map_err(|source| PooledHeartbeatError::Checkout { source })?;
        Ok(PostgresDatabase { client })
    }
}

impl HeartbeatDatabase for PooledHeartbeat {
    type Error = PooledHeartbeatError;

    fn upsert<'database>(
        &'database self,
        worker_id: &'database str,
        hostname: &'database str,
    ) -> HeartbeatFuture<'database, (), Self::Error> {
        Box::pin(async move {
            let database = self.database().await?;
            let written = timeout(HEARTBEAT_CALL_TIMEOUT, database.upsert(worker_id, hostname))
                .await
                .map_err(|_elapsed| PooledHeartbeatError::Timeout)?
                .map_err(|source| PooledHeartbeatError::Query { source })?;
            Ok(written)
        })
    }

    fn prune(&self, retention_seconds: f64) -> HeartbeatFuture<'_, (), Self::Error> {
        Box::pin(async move {
            let database = self.database().await?;
            let pruned = timeout(HEARTBEAT_CALL_TIMEOUT, database.prune(retention_seconds))
                .await
                .map_err(|_elapsed| PooledHeartbeatError::Timeout)?
                .map_err(|source| PooledHeartbeatError::Query { source })?;
            Ok(pruned)
        })
    }

    fn deregister<'database>(
        &'database self,
        worker_id: &'database str,
    ) -> HeartbeatFuture<'database, (), Self::Error> {
        Box::pin(async move {
            let database = self.database().await?;
            let deregistered = timeout(HEARTBEAT_CALL_TIMEOUT, database.deregister(worker_id))
                .await
                .map_err(|_elapsed| PooledHeartbeatError::Timeout)?
                .map_err(|source| PooledHeartbeatError::Query { source })?;
            Ok(deregistered)
        })
    }

    fn count_live_workers(
        &self,
        window_seconds: f64,
    ) -> HeartbeatFuture<'_, Vec<Option<i32>>, Self::Error> {
        Box::pin(async move {
            let database = self.database().await?;
            let counts = timeout(
                HEARTBEAT_CALL_TIMEOUT,
                database.count_live_workers(window_seconds),
            )
            .await
            .map_err(|_elapsed| PooledHeartbeatError::Timeout)?
            .map_err(|source| PooledHeartbeatError::Query { source })?;
            Ok(counts)
        })
    }
}

// a stopped worker deregisters so a departed pod stops counting toward the live-worker census
pub struct HeartbeatTask {
    stop: Arc<Notify>,
    tasks: JoinSet<()>,
}

impl HeartbeatTask {
    #[must_use]
    pub async fn start<Database>(
        heartbeat: Arc<ProxyWorkerHeartbeat>,
        database: Arc<Database>,
    ) -> Self
    where
        Database: HeartbeatDatabase + Send + Sync + 'static,
    {
        heartbeat.beat(database.as_ref()).await;
        let stop = Arc::new(Notify::new());
        let mut tasks = JoinSet::new();
        tasks.spawn(run(heartbeat, database, Arc::clone(&stop)));
        Self { stop, tasks }
    }

    pub async fn stop(self) -> Result<(), JoinError> {
        self.stop.notify_one();
        let mut tasks = self.tasks;
        while let Some(outcome) = tasks.join_next().await {
            outcome?;
        }
        Ok(())
    }
}

async fn run<Database>(
    heartbeat: Arc<ProxyWorkerHeartbeat>,
    database: Arc<Database>,
    stop: Arc<Notify>,
) where
    Database: HeartbeatDatabase + Send + Sync + 'static,
{
    loop {
        let tick = Box::pin(sleep(Duration::from_secs(u64::from(
            HEARTBEAT_INTERVAL_SECONDS,
        ))));
        let stopping = Box::pin(stop.notified());
        match select(tick, stopping).await {
            Either::Left(_) => heartbeat.beat(database.as_ref()).await,
            Either::Right(_) => break,
        }
    }
    heartbeat.deregister(database.as_ref()).await;
}
