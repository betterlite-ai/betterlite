use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_core::duration::seconds::duration_in_seconds;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::budget_sweep::phase::{PhaseRunner, ResetPhase};
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::spend_flush::redis::leader::dispatch::SpendFlushPass;
use betterlite_db::spend_flush::redis::tags::DailyTagCommit;
use betterlite_db::spend_flush::service::{ServiceFuture, SpendLogsService};
use betterlite_db::spend_partitions::catalog::RemainingBudget;
use betterlite_db::spend_partitions::manager::PartitionMaintenanceError;
use betterlite_db::spend_retention::batches::settings::{
    BATCH_SIZE_KEY, BATCH_TIMEOUT_KEY, CleanupGeneralSettings, DurationParser, MAX_BATCHES_KEY,
    RUN_BUDGET_KEY, SettingValue,
};
use betterlite_db::spend_retention::runner::partitions::PartitionMaintenance;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_logging::alert_dispatch::Alert;
use betterlite_server_management::model_alerts::ModelAlertSender;
use betterlite_server_management::model_alerts::fallback_stats::FallbackMetricSource;
use betterlite_server_ops::periodic_reloads::config_rows::ReloadConfigRows;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use serde::de::IgnoredAny;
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

pub(super) struct DurationAdapter {
    pub(super) timezone: Option<String>,
    pub(super) database: TimeZoneDatabase,
}

impl DurationParser for DurationAdapter {
    type Failure = JobBodyError;

    fn duration_seconds(&self, spec: &str) -> Result<i64, JobBodyError> {
        duration_in_seconds(spec, Utc::now(), self.timezone.as_deref(), &self.database)
            .map(|duration| duration.seconds)
            .map_err(|error| JobBodyError::Message {
                message: error.to_string(),
            })
    }
}

fn setting_value(value: &JsonValue) -> Option<SettingValue> {
    match value {
        JsonValue::Null => None,
        JsonValue::Bool(flag) => Some(SettingValue::Flag(*flag)),
        JsonValue::Number(number) => Some(SettingValue::Number(number.clone())),
        JsonValue::String(text) => Some(SettingValue::Text(text.clone())),
        JsonValue::Array(_) | JsonValue::Object(_) => Some(SettingValue::Nested(IgnoredAny)),
    }
}

pub(super) fn cleanup_general_settings(store: &SettingsStore) -> CleanupGeneralSettings {
    let mut general = CleanupGeneralSettings::default();
    for (key, value) in store.iter() {
        let slot = match key {
            BATCH_SIZE_KEY => &mut general.batch_size,
            MAX_BATCHES_KEY => &mut general.max_batches,
            RUN_BUDGET_KEY => &mut general.run_budget,
            BATCH_TIMEOUT_KEY => &mut general.batch_timeout,
            "maximum_spend_logs_retention_period" => &mut general.spend_logs_retention,
            "maximum_autorouter_session_retention_period" => &mut general.session_retention,
            "maximum_health_check_retention_period" => &mut general.health_check_retention,
            "maximum_daily_tag_spend_retention_period" => &mut general.tag_spend_retention,
            "use_spend_logs_partitioning" => &mut general.use_spend_logs_partitioning,
            _ => continue,
        };
        *slot = setting_value(value);
    }
    general
}
