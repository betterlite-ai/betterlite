use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::duration::seconds::duration_in_seconds;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::budget_sweep::phase::{PhaseRunner, ResetPhase};
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::spend_flush::redis::leader::dispatch::SpendFlushPass;
use betterlite_db::spend_flush::redis::tags::DailyTagCommit;
use betterlite_db::spend_flush::service::{ServiceFuture, SpendLogsService};
use betterlite_db::spend_partitions::catalog::RemainingBudget;
use betterlite_db::spend_partitions::manager::PartitionMaintenanceError;
use betterlite_db::spend_retention::batches::settings::DurationParser;
use betterlite_db::spend_retention::runner::clock::CleanupClock as SpendCleanupClock;
use betterlite_db::spend_retention::runner::partitions::PartitionMaintenance;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_db::team_window_reset::window_cache_roll::WindowDurationSeconds;
use betterlite_logging::alert_dispatch::Alert;
use betterlite_server_management::model_alerts::ModelAlertSender;
use betterlite_server_management::model_alerts::fallback_stats::FallbackMetricSource;
use betterlite_server_ops::periodic_reloads::config_rows::ReloadConfigRows;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use tokio_postgres::Client;

use super::error::JobBodyError;
use super::ports::{
    DailyTagCommitPort, FallbackMetricPort, ModelAlertPort, PartitionPort, ReloadRowsPort,
    ResetPhasePort, SpendFlushPassPort, SpendLogsPort,
};

pub(super) struct FlushPassAdapter(pub(super) Arc<dyn SpendFlushPassPort>);

impl SpendFlushPass for FlushPassAdapter {
    type Error = JobBodyError;

    fn commit_spend_updates(&self, retries: u32) -> ServiceFuture<'_, Result<(), JobBodyError>> {
        self.0.commit_spend_updates(retries)
    }
}

pub(super) struct TagAdapter(pub(super) Arc<dyn DailyTagCommitPort>);

impl DailyTagCommit for TagAdapter {
    type Error = JobBodyError;

    fn commit_daily_tag_spend(&self, retries: u32) -> ServiceFuture<'_, Result<(), JobBodyError>> {
        self.0.commit_daily_tag_spend(retries)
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

pub(super) struct PhasesAdapter(pub(super) Arc<dyn ResetPhasePort>);

impl PhaseRunner for PhasesAdapter {
    type Failure = JobBodyError;

    async fn run(&mut self, phase: ResetPhase) -> Result<(), JobBodyError> {
        self.0.run(phase).await
    }
}

pub(super) struct RowsAdapter(pub(super) Arc<dyn ReloadRowsPort>);

impl ReloadConfigRows for RowsAdapter {
    type Error = JobBodyError;

    async fn read_schedule(&self) -> Result<Option<ReloadSchedule>, JobBodyError> {
        self.0.read_schedule().await
    }

    async fn record_run(&self, ran_at: DateTime<Utc>) -> Result<(), JobBodyError> {
        self.0.record_run(ran_at).await
    }

    async fn read_beta_headers(&self) -> Result<Option<ConfigParamRow>, JobBodyError> {
        self.0.read_beta_headers().await
    }

    async fn write_beta_headers(&self, value: JsonData) -> Result<(), JobBodyError> {
        self.0.write_beta_headers(value).await
    }

    async fn evict_beta_headers(&self) -> Result<(), JobBodyError> {
        self.0.evict_beta_headers().await
    }
}

pub(super) struct FallbackSourceAdapter(pub(super) Arc<dyn FallbackMetricPort>);

#[async_trait]
impl FallbackMetricSource for FallbackSourceAdapter {
    type Error = JobBodyError;

    async fn fallback_metric(&self) -> Result<String, JobBodyError> {
        self.0.fallback_metric().await
    }
}

pub(super) struct AlertSenderAdapter(pub(super) Arc<dyn ModelAlertPort>);

#[async_trait]
impl ModelAlertSender for AlertSenderAdapter {
    type Error = JobBodyError;

    async fn send_alert(&self, alert: Alert<'_>) -> Result<(), JobBodyError> {
        self.0.send_alert(alert).await
    }
}

pub(super) struct PartitionsAdapter(pub(super) Arc<dyn PartitionPort>);

impl PartitionMaintenance for PartitionsAdapter {
    async fn is_partitioned(&self, client: &mut Client, remaining: RemainingBudget<'_>) -> bool {
        self.0.is_partitioned(client, remaining).await
    }

    async fn ensure_upcoming(&self, client: &mut Client, remaining: RemainingBudget<'_>) {
        self.0.ensure_upcoming(client, remaining).await;
    }

    async fn drop_expired(
        &self,
        client: &mut Client,
        cutoff: DateTime<Utc>,
        remaining: RemainingBudget<'_>,
    ) -> Result<Vec<String>, PartitionMaintenanceError> {
        self.0.drop_expired(client, cutoff, remaining).await
    }
}

pub(crate) struct DurationAdapter {
    pub(crate) timezone: Option<String>,
    pub(crate) database: TimeZoneDatabase,
    pub(crate) clock: Arc<dyn SpendCleanupClock>,
}

impl DurationAdapter {
    fn seconds(&self, spec: &str) -> Result<i64, JobBodyError> {
        duration_in_seconds(
            spec,
            self.clock.utc_now(),
            self.timezone.as_deref(),
            &self.database,
        )
        .map(|duration| duration.seconds)
        .map_err(JobBodyError::from)
    }
}

impl DurationParser for DurationAdapter {
    type Failure = JobBodyError;

    fn duration_seconds(&self, spec: &str) -> Result<i64, JobBodyError> {
        self.seconds(spec)
    }
}

impl WindowDurationSeconds for DurationAdapter {
    type Failure = JobBodyError;

    fn duration_seconds(&self, budget_duration: &str) -> Result<i64, JobBodyError> {
        self.seconds(budget_duration)
    }
}
