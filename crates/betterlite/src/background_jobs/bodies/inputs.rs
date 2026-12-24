use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::budget_reset::BudgetResetSettings as RotationResetSettings;
use betterlite_config::sections::key_rotation::Settings as KeyRotationSettings;
use betterlite_db::budget_sweep::settings::BudgetResetSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_retention::runner::clock::CleanupClock as SpendCleanupClock;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_server::spend::runtime::SpendRuntimeSlot;
use betterlite_server_management::key_rotation::ports::{KeyRegenerator, RotationClock};
use betterlite_server_management::ui_session_cleanup::ports::{
    CleanupClock, DeletedKeyHook, VerificationTokenDeleter,
};
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use super::ports::{
    DailyTagCommitPort, FallbackMetricPort, ModelAlertPort, PartitionPort, ReloadRowsPort,
    ResetPhasePort, SpendFlushPassPort, SpendLogsPort,
};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::JobFn;

use super::super::inputs::CurrentGeneralSettings;
use super::super::ports::SpendLockManager;

pub struct SpendFlushInputs {
    pub redis_pass: Arc<dyn SpendFlushPassPort>,
    pub memory_pass: Arc<dyn SpendFlushPassPort>,
    pub redis_tags: Arc<dyn DailyTagCommitPort>,
    pub memory_tags: Arc<dyn DailyTagCommitPort>,
    pub logs: Arc<dyn SpendLogsPort>,
}

// What SpendLogCleanup().cleanup_old_spend_logs reads on each run, so start builds the one body both schedulers add
pub struct CleanupJobInputs {
    pub store: Arc<PostgresStore>,
    pub lock: Arc<dyn SpendLockManager>,
    pub current_settings: CurrentGeneralSettings,
    pub environment: BTreeMap<String, String>,
    pub partitions: Arc<dyn PartitionPort>,
    pub clock: Arc<dyn SpendCleanupClock>,
    pub registry: Arc<CollectorRegistry>,
    pub timezone: Option<String>,
    pub timezones: TimeZoneDatabase,
}

pub struct JobBodyInputs {
    pub budget_reset_settings: BudgetResetSettings,
    pub budget_phases: Arc<dyn ResetPhasePort>,
    pub database: DatabaseHandle,
    // Started.spend_runtime: start installs the runtime after the handles exist, so every run reads the slot
    pub spend_runtime: SpendRuntimeSlot,
    pub spend_flush: SpendFlushInputs,
    pub current_general_settings: CurrentGeneralSettings,
    pub timezones: TimeZoneDatabase,
    pub tasks: TaskTracker,
    pub periodic_reloads: Arc<PeriodicReloads>,
    pub reload_sources: ReloadSources,
    pub reload_rows: Arc<dyn ReloadRowsPort>,
    pub fallback_metric: Arc<dyn FallbackMetricPort>,
    pub model_alert: Arc<dyn ModelAlertPort>,
    pub key_regenerator: Arc<dyn KeyRegenerator>,
    pub key_rotation_settings: KeyRotationSettings,
    pub rotation_reset_settings: RotationResetSettings,
    pub rotation_clock: Arc<dyn RotationClock>,
    pub ui_deleter: Arc<dyn VerificationTokenDeleter>,
    pub deleted_key_hook: Arc<dyn DeletedKeyHook>,
    pub ui_cleanup_clock: Arc<dyn CleanupClock>,
    pub ui_cleanup_batch_size: i64,
    // the cleanup_job body start built, moved into BackgroundJobHandles.cleanup unchanged
    pub cleanup: JobFn,
}
