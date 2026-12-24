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
use betterlite_server_inference::shadow_evaluation::pipeline::{JobSpendFuture, JobSpendReader};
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
    pub write: ShadowWrite,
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

// B4085's JobSpendReader over the read callable: a job's budget gate reads the counter its attempts advance.
pub struct ShadowSpendReader {
    pub read: ShadowRead,
}

impl JobSpendReader for ShadowSpendReader {
    fn read_spend<'reader>(
        &'reader self,
        counter_key: &'reader str,
        fallback_spend: Decimal,
        max_budget: Decimal,
    ) -> JobSpendFuture<'reader> {
        (self.read)(counter_key.to_owned(), fallback_spend, max_budget)
    }
}

// B4083's ShadowTables over the shared store: one pooled session per call, so no connection outlives a query.
pub struct StoreShadowTables {
    pub store: Arc<PostgresStore>,
}

impl StoreShadowTables {
    async fn load_active_jobs(&self, now: DateTime<Utc>) -> Result<Vec<ShadowJobRow>, DbError> {
        let client = self.store.session().await?;
        let tables = PostgresShadowTables { client };
        tables.find_active_jobs(now).await.map_err(backend)
    }

    async fn load_attempt_stats(
        &self,
        job_ids: &[String],
    ) -> Result<Vec<JobAttemptStats>, DbError> {
        let client = self.store.session().await?;
        let tables = PostgresShadowTables { client };
        tables.attempt_stats(job_ids).await.map_err(backend)
    }

    async fn store_attempt(&self, attempt: &ShadowAttemptRow) -> Result<(), DbError> {
        let client = self.store.session().await?;
        let tables = PostgresShadowTables { client };
        tables.insert_attempt(attempt).await.map_err(backend)
    }

    async fn store_funnel(&self, job_id: &str, counters: FunnelCounters) -> Result<(), DbError> {
        let client = self.store.session().await?;
        let tables = PostgresShadowTables { client };
        tables
            .upsert_funnel(job_id, counters)
            .await
            .map_err(backend)
    }
}

impl ShadowTables for StoreShadowTables {
    type Error = DbError;

    fn find_active_jobs(&self, now: DateTime<Utc>) -> ShadowFuture<'_, Vec<ShadowJobRow>, DbError> {
        Box::pin(self.load_active_jobs(now))
    }

    fn attempt_stats<'database>(
        &'database self,
        job_ids: &'database [String],
    ) -> ShadowFuture<'database, Vec<JobAttemptStats>, DbError> {
        Box::pin(self.load_attempt_stats(job_ids))
    }

    fn insert_attempt<'database>(
        &'database self,
        attempt: &'database ShadowAttemptRow,
    ) -> ShadowFuture<'database, (), DbError> {
        Box::pin(self.store_attempt(attempt))
    }

    fn upsert_funnel<'database>(
        &'database self,
        job_id: &'database str,
        counters: FunnelCounters,
    ) -> ShadowFuture<'database, (), DbError> {
        Box::pin(self.store_funnel(job_id, counters))
    }
}
