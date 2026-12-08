use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_auth::auth_key_budgets::spend::SpendReadError;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::shadow_tables::postgres::PostgresShadowTables;
use betterlite_db::shadow_tables::rows::{
    FunnelCounters, JobAttemptStats, ShadowAttemptRow, ShadowFuture, ShadowJobRow, ShadowTables,
};
use betterlite_server_inference::shadow_eval_job_loading::attempt::{SpendCounter, SpendFuture};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

pub type ShadowReadFuture = Pin<Box<dyn Future<Output = Result<Decimal, SpendReadError>> + Send>>;
pub type ShadowWriteFuture = Pin<Box<dyn Future<Output = Result<(), SpendIncrementError>> + Send>>;

pub type ShadowRead = Arc<dyn Fn(String, Decimal, Decimal) -> ShadowReadFuture + Send + Sync>;
pub type ShadowWrite = Arc<dyn Fn(String, Decimal) -> ShadowWriteFuture + Send + Sync>;

// B4083's two spend callables: read the cross-pod job counter with its fallback floor, and add a cost to it.
#[derive(Clone)]
pub struct ShadowSpend {
    pub read_spend: ShadowRead,
    pub write_spend: ShadowWrite,
}

// B4085's SpendCounter over the write callable: one attempt's eval-leg cost goes to the job's counter key.
#[derive(Clone)]
pub struct ShadowSpendCounter {
    write: ShadowWrite,
}

impl ShadowSpendCounter {
    pub const fn new(write: ShadowWrite) -> Self {
        Self { write }
    }
}

impl SpendCounter for ShadowSpendCounter {
    type Error = SpendIncrementError;

    fn add_spend<'counter>(
        &'counter self,
        counter_key: &'counter str,
        cost: Decimal,
    ) -> SpendFuture<'counter, (), SpendIncrementError> {
        let write = Arc::clone(&self.write);
        let key = counter_key.to_owned();
        Box::pin(async move { write(key, cost).await })
    }
}

// B4083's ShadowTables over the shared store: one pooled session per call, so no connection outlives a query.
pub struct StoreShadowTables {
    store: Arc<PostgresStore>,
}

impl StoreShadowTables {
    pub const fn new(store: Arc<PostgresStore>) -> Self {
        Self { store }
    }
}

impl ShadowTables for StoreShadowTables {
    type Error = DbError;

    fn find_active_jobs(&self, now: DateTime<Utc>) -> ShadowFuture<'_, Vec<ShadowJobRow>, DbError> {
        Box::pin(async move {
            let client = self.store.session().await?;
            PostgresShadowTables { client }
                .find_active_jobs(now)
                .await
                .map_err(backend)
        })
    }

    fn attempt_stats<'database>(
        &'database self,
        job_ids: &'database [String],
    ) -> ShadowFuture<'database, Vec<JobAttemptStats>, DbError> {
        Box::pin(async move {
            let client = self.store.session().await?;
            PostgresShadowTables { client }
                .attempt_stats(job_ids)
                .await
                .map_err(backend)
        })
    }

    fn insert_attempt<'database>(
        &'database self,
        attempt: &'database ShadowAttemptRow,
    ) -> ShadowFuture<'database, (), DbError> {
        Box::pin(async move {
            let client = self.store.session().await?;
            PostgresShadowTables { client }
                .insert_attempt(attempt)
                .await
                .map_err(backend)
        })
    }

    fn upsert_funnel<'database>(
        &'database self,
        job_id: &'database str,
        counters: FunnelCounters,
    ) -> ShadowFuture<'database, (), DbError> {
        Box::pin(async move {
            let client = self.store.session().await?;
            PostgresShadowTables { client }
                .upsert_funnel(job_id, counters)
                .await
                .map_err(backend)
        })
    }
}
