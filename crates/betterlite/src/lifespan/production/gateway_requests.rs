use std::sync::Arc;
use std::time::Duration;

use betterlite_db::gateway_request_tracking::commit_gateway_requests::{
    CommitFuture, GatewayRequestsDatabase,
};
use betterlite_db::gateway_request_tracking::flush_gateway_requests::flush_gateway_requests;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::gateway_request_tracking::gateway_request_redis::GatewayRequestRedisBuffer;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use thiserror::Error;
use tokio::time::{error::Elapsed, timeout};
use tokio_postgres::types::ToSql;

use crate::background_jobs::ports::GatewayFlush;
use crate::job_scheduler::BoxFuture;

pub(crate) const GATEWAY_FLUSH_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub(crate) enum GatewayFlushFailure {
    #[error("the database session could not be acquired: {0}")]
    Session(#[source] DbError),
    #[error("the gateway request upsert timed out after {0:?}")]
    Timeout(Duration, #[source] Elapsed),
    #[error("the gateway request upsert failed: {0}")]
    Driver(#[source] tokio_postgres::Error),
}

// the one way the accumulator reaches the database: the scheduled job and the stop step both upsert through it
pub(crate) struct BoundedGatewayRequests {
    pub(crate) store: Arc<PostgresStore>,
    pub(crate) deadline: Duration,
}

impl GatewayRequestsDatabase for BoundedGatewayRequests {
    type Error = GatewayFlushFailure;
    fn execute_upsert<'call>(
        &'call self,
        sql: &'call str,
        parameters: Vec<&'call (dyn ToSql + Sync)>,
    ) -> CommitFuture<'call, u64, Self::Error> {
        Box::pin(async move {
            let upsert = async {
                let client = self
                    .store
                    .session()
                    .await
                    .map_err(GatewayFlushFailure::Session)?;
                client
                    .execute_raw(sql, parameters)
                    .await
                    .map_err(GatewayFlushFailure::Driver)
            };
            timeout(self.deadline, upsert)
                .await
                .map_err(|source| GatewayFlushFailure::Timeout(self.deadline, source))?
        })
    }
}

// update_gateway_requests_job's writers: the bounded upsert and the Redis buffer LiteLLM resolves once at registration
struct JobFlush {
    database: BoundedGatewayRequests,
    buffer: Option<GatewayRequestRedisBuffer>,
}

#[must_use]
pub(crate) fn gateway_flush(
    database: BoundedGatewayRequests,
    buffer: Option<GatewayRequestRedisBuffer>,
) -> GatewayFlush {
    let flush = Arc::new(JobFlush { database, buffer });
    Arc::new(
        move |accumulator: Arc<GatewayRequestAccumulator>| -> BoxFuture<'static, ()> {
            let writers = Arc::clone(&flush);
            Box::pin(async move {
                flush_gateway_requests(&writers.database, &accumulator, writers.buffer.as_ref())
                    .await;
            })
        },
    )
}
