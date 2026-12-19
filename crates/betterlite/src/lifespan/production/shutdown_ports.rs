use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_db::gateway_request_tracking::commit_gateway_requests::{
    CommitFuture, GatewayRequestsDatabase,
};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_flush::redis::jobs::SPEND_JOB_RETRIES;
use betterlite_db::spend_flush::redis::leader::dispatch::{
    SpendFlushPass, SpendUpdateTransactionHandler as Handler,
};
use betterlite_db::spend_flush::service::{ServiceFuture, SpendLogsService};
use thiserror::Error;
use tokio::time::{error::Elapsed, timeout};
use tokio_postgres::types::ToSql;

use super::shutdown::SpendStopPorts;
use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::{SpendFlushPassPort, SpendLogsPort};
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{RuntimeRef, StepResult};

pub(super) struct PassAdapter(pub(super) Arc<dyn SpendFlushPassPort>);

impl SpendFlushPass for PassAdapter {
    type Error = JobBodyError;
    fn commit_spend_updates(&self, retries: u32) -> ServiceFuture<'_, Result<(), JobBodyError>> {
        self.0.commit_spend_updates(retries)
    }
}

pub(super) struct LogsAdapter(pub(super) Arc<dyn SpendLogsPort>);

impl SpendLogsService for LogsAdapter {
    type Error = JobBodyError;
    fn recover_parked_logs(&self) -> ServiceFuture<'_, usize> {
        self.0.recover_parked_logs()
    }
    fn queued_transactions(&self) -> i64 {
        self.0.queued_transactions()
    }
    fn update_spend_logs(&self) -> ServiceFuture<'_, Result<(), JobBodyError>> {
        self.0.update_spend_logs()
    }
    fn run_spend_logs(&self) -> ServiceFuture<'_, Result<(), JobBodyError>> {
        self.0.run_spend_logs()
    }
}

#[derive(Debug, Error)]
pub(super) enum GatewayFlushFailure {
    #[error("the database session could not be acquired: {0}")]
    Session(#[source] DbError),
    #[error("the gateway request upsert timed out after {0:?}")]
    Timeout(Duration, #[source] Elapsed),
    #[error("the gateway request upsert failed: {0}")]
    Driver(#[source] tokio_postgres::Error),
}

pub(super) struct BoundedGatewayRequests {
    pub(super) store: Arc<PostgresStore>,
    pub(super) deadline: Duration,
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

pub(super) async fn flush_spend(
    runtime: RuntimeRef<'_>,
    ports: Option<&SpendStopPorts>,
) -> StepResult<()> {
    let (Some(rt), Some(stop)) = (runtime, ports) else {
        return Ok(());
    };
    rt.sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    rt.shutdown_signal.cancel();
    rt.tasks.close();
    rt.tasks.wait().await;
    let redis = PassAdapter(Arc::clone(&stop.redis_pass));
    let memory = PassAdapter(Arc::clone(&stop.memory_pass));
    Handler::select(rt.settings.use_redis_transaction_buffer, &redis, &memory)
        .commit_spend_updates(SPEND_JOB_RETRIES)
        .await
        .map_err(|error| StepError::new("flush_spend_counters", error))
}

pub(super) async fn drain_logs(
    runtime: RuntimeRef<'_>,
    ports: Option<&SpendStopPorts>,
) -> StepResult<()> {
    match (runtime, ports) {
        (Some(rt), Some(stop)) => {
            let logs = LogsAdapter(Arc::clone(&stop.spend_logs));
            rt.shutdown(&logs)
                .await
                .map_err(|error| StepError::new("drain_spend_logs", error))
        }
        (None, _) | (Some(_), None) => Ok(()),
    }
}
