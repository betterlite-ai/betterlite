use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::budget_sweep::phase::ResetPhase;
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::spend_partitions::catalog::RemainingBudget;
use betterlite_db::spend_partitions::manager::PartitionMaintenanceError;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_logging::alert_dispatch::Alert;
use chrono::{DateTime, Utc};
use tokio_postgres::Client;

use crate::job_scheduler::BoxFuture;

use super::error::JobBodyError;

pub trait SpendFlushPassPort: Send + Sync {
    fn commit_spend_updates(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>>;
}

pub trait DailyTagCommitPort: Send + Sync {
    fn commit_daily_tag_spend(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>>;
}

pub trait SpendLogsPort: Send + Sync {
    fn recover_parked_logs(&self) -> BoxFuture<'_, usize>;
    fn queued_transactions(&self) -> i64;
    fn update_spend_logs(&self) -> BoxFuture<'_, Result<(), JobBodyError>>;
    fn run_spend_logs(&self) -> BoxFuture<'_, Result<(), JobBodyError>>;
}

pub trait ResetPhasePort: Send + Sync {
    fn run(&self, phase: ResetPhase) -> BoxFuture<'_, Result<(), JobBodyError>>;
}

#[async_trait]
pub trait ReloadRowsPort: Send + Sync {
    async fn read_schedule(&self) -> Result<Option<ReloadSchedule>, JobBodyError>;
    async fn record_run(&self, ran_at: DateTime<Utc>) -> Result<(), JobBodyError>;
    async fn read_beta_headers(&self) -> Result<Option<ConfigParamRow>, JobBodyError>;
    async fn write_beta_headers(&self, value: JsonData) -> Result<(), JobBodyError>;
    async fn evict_beta_headers(&self) -> Result<(), JobBodyError>;
}

#[async_trait]
pub trait FallbackMetricPort: Send + Sync {
    async fn fallback_metric(&self) -> Result<String, JobBodyError>;
}

#[async_trait]
pub trait ModelAlertPort: Send + Sync {
    async fn send_alert(&self, alert: Alert<'_>) -> Result<(), JobBodyError>;
}

#[async_trait]
pub trait PartitionPort: Send + Sync {
    async fn is_partitioned(&self, client: &mut Client, remaining: RemainingBudget<'_>) -> bool;

    async fn ensure_upcoming(&self, client: &mut Client, remaining: RemainingBudget<'_>);

    async fn drop_expired(
        &self,
        client: &mut Client,
        cutoff: DateTime<Utc>,
        remaining: RemainingBudget<'_>,
    ) -> Result<Vec<String>, PartitionMaintenanceError>;
}
