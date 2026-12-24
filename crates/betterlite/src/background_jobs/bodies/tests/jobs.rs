use std::collections::BTreeMap;
use std::future::ready;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_core::duration::error::DurationError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::budget_sweep::phase::{PhaseRunner as _, ResetPhase};
use betterlite_db::queues::pod_lock::LockCache as _;
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::spend_flush::redis::leader::dispatch::SpendFlushPass as _;
use betterlite_db::spend_flush::redis::tags::{DailyTagCommit as _, TagCommitFailure as _};
use betterlite_db::spend_flush::service::SpendLogsService as _;
use betterlite_db::spend_retention::batches::settings::{
    CleanupGeneralSettings, DurationParser as _, SettingValue,
};
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_models::decisions::Json;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSlot};
use betterlite_server_management::model_alerts::ModelAlertSender as _;
use betterlite_server_management::model_alerts::fallback_stats::FallbackMetricSource as _;
use betterlite_server_ops::periodic_reloads::config_rows::ReloadConfigRows as _;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde_json::Number;
use tokio::time::Instant;

use super::super::adapters::{
    AlertSenderAdapter, DurationAdapter, FallbackSourceAdapter, FlushPassAdapter, LogsAdapter,
    PhasesAdapter, RowsAdapter, TagAdapter,
};
use super::super::error::JobBodyError;
use super::super::inputs::{CleanupJobInputs, JobBodyInputs, SpendFlushInputs};
use super::super::job_handles;
use super::super::jobs::spend_cleanup::{SharedCleanupClock, cleanup_job};
use super::super::locks::SharedLockCache;
use super::support::{
    Case, FixedClock, FixedSpendCleanupClock, QuietService, RecordingAlert, RecordingDeletedHook,
    RecordingDeleter, RecordingLock, RecordingLogs, RecordingMetric, RecordingPartitions,
    RecordingPass, RecordingPhases, RecordingRegenerator, RecordingRows, RecordingTag,
    catalog_provenance, fixed_now, general_settings, handle_without_database, reload_sources,
    reset_settings, rotation_reset_settings, rotation_settings, runtime, tracker,
};
use crate::background_jobs::inputs::CurrentGeneralSettings;
use crate::background_jobs::ports::SpendLockManager;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;

const RUNS_METRIC: &str = "litellm_spend_log_cleanup_runs_total";

struct Fakes {
    redis_pass: Arc<RecordingPass>,
    memory_pass: Arc<RecordingPass>,
    redis_tags: Arc<RecordingTag>,
    memory_tags: Arc<RecordingTag>,
    logs: Arc<RecordingLogs>,
    phases: Arc<RecordingPhases>,
    rows: Arc<RecordingRows>,
    metric: Arc<RecordingMetric>,
    alert: Arc<RecordingAlert>,
    partitions: Arc<RecordingPartitions>,
    lock: Arc<RecordingLock>,
    registry: Arc<CollectorRegistry>,
}

impl Fakes {
    fn new(lock_outcome: Option<bool>) -> Self {
        Self::with_partitions(lock_outcome, false)
    }

    fn with_partitions(lock_outcome: Option<bool>, partitioned: bool) -> Self {
        Self {
            redis_pass: RecordingPass::succeeding(),
            memory_pass: RecordingPass::succeeding(),
            redis_tags: RecordingTag::succeeding(),
            memory_tags: RecordingTag::succeeding(),
            logs: RecordingLogs::with_queued(2),
            phases: RecordingPhases::new(),
            rows: RecordingRows::empty(),
            metric: RecordingMetric::succeeding(),
            alert: RecordingAlert::new(),
            partitions: RecordingPartitions::new(partitioned),
            lock: RecordingLock::new(lock_outcome),
            registry: Arc::new(CollectorRegistry::default()),
        }
    }

    fn inputs(
        &self,
        handle: DatabaseHandle,
        spend_runtime: Option<Arc<SpendRuntime>>,
    ) -> JobBodyInputs {
        let slot = SpendRuntimeSlot::default();
        if let Some(installed) = spend_runtime {
            slot.set(installed)
                .unwrap_or_else(|_| panic!("the runtime slot was already set"));
        }
        self.slot_inputs(handle, slot)
    }

    fn slot_inputs(
        &self,
        handle: DatabaseHandle,
        spend_runtime: SpendRuntimeSlot,
    ) -> JobBodyInputs {
        let cleanup = cleanup_job(self.cleanup_inputs(&handle));
        JobBodyInputs {
            budget_reset_settings: reset_settings(),
            budget_phases: Arc::<RecordingPhases>::clone(&self.phases),
            database: handle,
            spend_runtime,
            spend_flush: SpendFlushInputs {
                redis_pass: Arc::<RecordingPass>::clone(&self.redis_pass),
                memory_pass: Arc::<RecordingPass>::clone(&self.memory_pass),
                redis_tags: Arc::<RecordingTag>::clone(&self.redis_tags),
                memory_tags: Arc::<RecordingTag>::clone(&self.memory_tags),
                logs: Arc::<RecordingLogs>::clone(&self.logs),
            },
            current_general_settings: current(general_settings()),
            timezones: TimeZoneDatabase::none(),
            tasks: tracker(),
            periodic_reloads: Arc::new(PeriodicReloads::new(&catalog_provenance(), fixed_now())),
            reload_sources: reload_sources(),
            reload_rows: Arc::<RecordingRows>::clone(&self.rows),
            fallback_metric: Arc::<RecordingMetric>::clone(&self.metric),
            model_alert: Arc::<RecordingAlert>::clone(&self.alert),
            key_regenerator: Arc::new(RecordingRegenerator),
            key_rotation_settings: rotation_settings(),
            rotation_reset_settings: rotation_reset_settings(),
            rotation_clock: Arc::new(FixedClock::at_fixed_now()),
            ui_deleter: Arc::new(RecordingDeleter),
            deleted_key_hook: Arc::new(RecordingDeletedHook),
            ui_cleanup_clock: Arc::new(FixedClock::at_fixed_now()),
            ui_cleanup_batch_size: 10,
            cleanup,
        }
    }

    fn cleanup_inputs(&self, handle: &DatabaseHandle) -> CleanupJobInputs {
        CleanupJobInputs {
            store: Arc::clone(&handle.store),
            lock: Arc::<RecordingLock>::clone(&self.lock),
            current_settings: current(general_settings()),
            environment: BTreeMap::new(),
            partitions: Arc::<RecordingPartitions>::clone(&self.partitions),
            clock: Arc::new(FixedSpendCleanupClock::at(Instant::now(), fixed_now())),
            registry: Arc::clone(&self.registry),
            timezone: None,
            timezones: TimeZoneDatabase::none(),
        }
    }

    fn lock(&self) -> Arc<dyn SpendLockManager> {
        Arc::<RecordingLock>::clone(&self.lock)
    }
}

fn current(store: SettingsStore) -> CurrentGeneralSettings {
    Arc::new(move || -> BoxFuture<'static, SettingsStore> { Box::pin(ready(store.clone())) })
}

fn settings_from_yaml(yaml: &str) -> SettingsStore {
    let values: BTreeMap<String, JsonValue> = serde_json::from_str(yaml).unwrap();
    let mut store = general_settings();
    store.load_yaml(values);
    store
}

fn cleanup_settings_for_test(store: &SettingsStore) -> CleanupGeneralSettings {
    let resolved = JsonValue::Object(store.resolved().into_iter().collect());
    serde_json::from_value(resolved).unwrap()
}

#[tokio::test]
async fn handles_update_spend_memory_branch_updates_logs_when_queued() {
    let fakes = Fakes::new(None);
    let handles = job_handles(fakes.inputs(handle_without_database(), None));
    (handles.update_spend)().await;
    assert_eq!(fakes.memory_pass.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.redis_pass.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fakes.memory_pass.retries.lock().unwrap().clone(),
        vec![3_u32]
    );
    assert_eq!(fakes.logs.recover.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.logs.update.load(Ordering::SeqCst), 1);
    (handles.update_spend)().await;
    assert_eq!(fakes.memory_pass.calls.load(Ordering::SeqCst), 2);
    assert_eq!(fakes.logs.recover.load(Ordering::SeqCst), 2);
    assert_eq!(fakes.logs.update.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn handles_update_spend_redis_branch_uses_redis_pass() {
    let spend_runtime = runtime(true, Some(false));
    let fakes = Fakes::new(None);
    let handles =
        job_handles(fakes.inputs(handle_without_database(), Some(Arc::clone(&spend_runtime))));
    (handles.update_spend)().await;
    assert_eq!(fakes.redis_pass.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.memory_pass.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fakes.redis_pass.retries.lock().unwrap().clone(),
        vec![3_u32]
    );
    assert_eq!(fakes.logs.update.load(Ordering::SeqCst), 1);
    spend_runtime.shutdown(&QuietService).await.unwrap();
}

#[tokio::test]
async fn handles_update_spend_failure_stops_before_logs() {
    let fakes = Fakes::new(None);
    let failing = RecordingPass::failing();
    let mut inputs = fakes.inputs(handle_without_database(), None);
    inputs.spend_flush.memory_pass = Arc::<RecordingPass>::clone(&failing);
    let handles = job_handles(inputs);
    (handles.update_spend)().await;
    assert_eq!(failing.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.logs.recover.load(Ordering::SeqCst), 0);
    assert_eq!(fakes.logs.update.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn update_spend_reads_the_runtime_on_each_tick() {
    let fakes = Fakes::new(None);
    let slot = SpendRuntimeSlot::default();
    let handles = job_handles(fakes.slot_inputs(handle_without_database(), Arc::clone(&slot)));
    (handles.update_spend)().await;
    assert_eq!(fakes.memory_pass.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.redis_pass.calls.load(Ordering::SeqCst), 0);
    let spend_runtime = runtime(true, Some(false));
    slot.set(Arc::clone(&spend_runtime))
        .unwrap_or_else(|_| panic!("the runtime slot was already set"));
    (handles.update_spend)().await;
    assert_eq!(fakes.memory_pass.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.redis_pass.calls.load(Ordering::SeqCst), 1);
    spend_runtime.shutdown(&QuietService).await.unwrap();
}

#[tokio::test]
async fn daily_tag_spend_reads_the_runtime_on_each_tick() {
    let fakes = Fakes::new(None);
    let slot = SpendRuntimeSlot::default();
    let handles = job_handles(fakes.slot_inputs(handle_without_database(), Arc::clone(&slot)));
    (handles.update_daily_tag_spend)().await;
    assert_eq!(fakes.memory_tags.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.redis_tags.calls.load(Ordering::SeqCst), 0);
    let spend_runtime = runtime(true, Some(false));
    slot.set(Arc::clone(&spend_runtime))
        .unwrap_or_else(|_| panic!("the runtime slot was already set"));
    (handles.update_daily_tag_spend)().await;
    assert_eq!(fakes.memory_tags.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.redis_tags.calls.load(Ordering::SeqCst), 1);
    spend_runtime.shutdown(&QuietService).await.unwrap();
}

#[tokio::test]
async fn handles_daily_tag_memory_branch_commits_with_retries() {
    let fakes = Fakes::new(None);
    let handles = job_handles(fakes.inputs(handle_without_database(), None));
    (handles.update_daily_tag_spend)().await;
    assert_eq!(fakes.memory_tags.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.redis_tags.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fakes.memory_tags.retries.lock().unwrap().clone(),
        vec![3_u32]
    );
}

#[tokio::test]
async fn handles_daily_tag_redis_branch_commits_redis_tags() {
    let spend_runtime = runtime(true, Some(false));
    let fakes = Fakes::new(None);
    let handles =
        job_handles(fakes.inputs(handle_without_database(), Some(Arc::clone(&spend_runtime))));
    (handles.update_daily_tag_spend)().await;
    assert_eq!(fakes.redis_tags.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.memory_tags.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fakes.redis_tags.retries.lock().unwrap().clone(),
        vec![3_u32]
    );
    spend_runtime.shutdown(&QuietService).await.unwrap();
}

#[tokio::test]
async fn handles_daily_tag_cancellation_completes_without_panicking() {
    let spend_runtime = runtime(true, Some(false));
    let mut fakes = Fakes::new(None);
    fakes.redis_tags = RecordingTag::cancelling();
    let handles =
        job_handles(fakes.inputs(handle_without_database(), Some(Arc::clone(&spend_runtime))));
    (handles.update_daily_tag_spend)().await;
    assert_eq!(fakes.redis_tags.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fakes.redis_tags.retries.lock().unwrap().clone(),
        vec![3_u32]
    );
    spend_runtime.shutdown(&QuietService).await.unwrap();
}

#[tokio::test]
async fn handles_monitor_stays_off_when_disabled() {
    let fakes = Fakes::new(None);
    let spend_runtime = runtime(false, Some(true));
    let disabled =
        job_handles(fakes.inputs(handle_without_database(), Some(Arc::clone(&spend_runtime))));
    let disabled_start = disabled.spend_logs_monitor.unwrap();
    disabled_start();
    assert!(!spend_runtime.monitor.is_running());
    spend_runtime.shutdown(&QuietService).await.unwrap();
    let null_switch = runtime(false, None);
    let null_handles =
        job_handles(fakes.inputs(handle_without_database(), Some(Arc::clone(&null_switch))));
    let null_start = null_handles.spend_logs_monitor.unwrap();
    null_start();
    assert!(!null_switch.monitor.is_running());
    null_switch.shutdown(&QuietService).await.unwrap();
}

#[tokio::test]
async fn handles_monitor_reads_the_runtime_when_it_starts() {
    let fakes = Fakes::new(None);
    let slot = SpendRuntimeSlot::default();
    let handles = job_handles(fakes.slot_inputs(handle_without_database(), Arc::clone(&slot)));
    let start = handles.spend_logs_monitor.unwrap();
    start();
    let spend_runtime = runtime(false, Some(false));
    slot.set(Arc::clone(&spend_runtime))
        .unwrap_or_else(|_| panic!("the runtime slot was already set"));
    assert!(!spend_runtime.monitor.is_running());
    start();
    assert!(spend_runtime.monitor.is_running());
    spend_runtime.shutdown(&QuietService).await.unwrap();
}

#[tokio::test]
async fn handles_monitor_starts_and_refuses_a_second_start() {
    let spend_runtime = runtime(false, Some(false));
    let fakes = Fakes::new(None);
    let handles =
        job_handles(fakes.inputs(handle_without_database(), Some(Arc::clone(&spend_runtime))));
    let start = handles.spend_logs_monitor.unwrap();
    start();
    assert!(spend_runtime.monitor.is_running());
    start();
    assert!(spend_runtime.monitor.is_running());
    spend_runtime.shutdown(&QuietService).await.unwrap();
    assert!(!spend_runtime.monitor.is_running());
}

#[tokio::test]
async fn handles_budget_reset_lock_outcomes_and_phases() {
    let case = Case::new().await;
    let phases = ["keys", "users", "teams", "tiers", "windows"];
    let leader = Fakes::new(Some(true));
    let leader_handles = job_handles(leader.inputs(case.handle(), None));
    let leader_job = (leader_handles.budget_reset)(leader.lock());
    (leader_job)().await;
    assert_eq!(
        leader.lock.events(),
        vec![
            String::from("acquire:reset_budget_job:Some(900):true"),
            String::from("release:reset_budget_job"),
        ]
    );
    assert_eq!(leader.phases.calls(), phases.to_vec());
    let follower = Fakes::new(Some(false));
    let follower_handles = job_handles(follower.inputs(case.handle(), None));
    let follower_job = (follower_handles.budget_reset)(follower.lock());
    (follower_job)().await;
    assert_eq!(
        follower.lock.events(),
        vec![String::from("acquire:reset_budget_job:Some(900):true")]
    );
    assert!(follower.phases.calls().is_empty());
    let unavailable = Fakes::new(None);
    let unavailable_handles = job_handles(unavailable.inputs(case.handle(), None));
    let unavailable_job = (unavailable_handles.budget_reset)(unavailable.lock());
    (unavailable_job)().await;
    assert_eq!(
        unavailable.lock.events(),
        vec![
            String::from("acquire:reset_budget_job:Some(900):true"),
            String::from("release:reset_budget_job"),
        ]
    );
    assert_eq!(unavailable.phases.calls(), phases.to_vec());
    case.close().await;
}

#[tokio::test]
async fn handles_budget_reset_without_database_skips_locking() {
    let fakes = Fakes::new(Some(true));
    let handles = job_handles(fakes.inputs(handle_without_database(), None));
    let job = (handles.budget_reset)(fakes.lock());
    (job)().await;
    assert!(fakes.lock.events().is_empty());
    assert!(fakes.phases.calls().is_empty());
}

#[tokio::test]
async fn handles_periodic_reload_reads_schedule_only_when_object_is_loaded() {
    let fakes = Fakes::new(None);
    let enabled_handles = job_handles(fakes.inputs(handle_without_database(), None));
    (enabled_handles.periodic_reload)().await;
    assert_eq!(fakes.rows.schedule_reads.load(Ordering::SeqCst), 1);
    let disabled = settings_from_yaml("{\"supported_db_objects\":[\"callbacks\"]}");
    let mut inputs = fakes.inputs(handle_without_database(), None);
    inputs.current_general_settings = current(disabled);
    let disabled_handles = job_handles(inputs);
    (disabled_handles.periodic_reload)().await;
    assert_eq!(fakes.rows.schedule_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn handles_fallback_stats_sends_alert_when_lock_granted() {
    let fakes = Fakes::new(Some(true));
    let handles = job_handles(fakes.inputs(handle_without_database(), None));
    let job = (handles.fallback_stats)(fakes.lock());
    (job)().await;
    assert_eq!(fakes.metric.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fakes.alert.messages(),
        vec![String::from("*Fallback Statistics:*\nfallback total: 3")]
    );
    assert_eq!(
        fakes.lock.events(),
        vec![String::from(
            "acquire:prometheus_fallback_stats_job:Some(3600):false"
        )]
    );
}

#[tokio::test]
async fn handles_fallback_stats_skips_when_lock_denied() {
    let fakes = Fakes::new(Some(false));
    let handles = job_handles(fakes.inputs(handle_without_database(), None));
    let job = (handles.fallback_stats)(fakes.lock());
    (job)().await;
    assert_eq!(fakes.metric.calls.load(Ordering::SeqCst), 0);
    assert!(fakes.alert.messages().is_empty());
    assert_eq!(
        fakes.lock.events(),
        vec![String::from(
            "acquire:prometheus_fallback_stats_job:Some(3600):false"
        )]
    );
}

#[tokio::test]
async fn handles_fallback_stats_runs_when_lock_is_unavailable() {
    let fakes = Fakes::new(None);
    let handles = job_handles(fakes.inputs(handle_without_database(), None));
    let job = (handles.fallback_stats)(fakes.lock());
    (job)().await;
    assert_eq!(fakes.metric.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fakes.alert.messages().len(), 1);
}

#[tokio::test]
async fn handles_key_rotation_acquires_shared_lock_and_releases() {
    let case = Case::new().await;
    let granted = Fakes::new(Some(true));
    let granted_handles = job_handles(granted.inputs(case.handle(), None));
    let granted_job = (granted_handles.key_rotation)(granted.lock());
    (granted_job)().await;
    assert_eq!(
        granted.lock.events(),
        vec![
            String::from("acquire:litellm_key_rotation_job:Some(600):true"),
            String::from("release:litellm_key_rotation_job"),
        ]
    );
    let denied = Fakes::new(Some(false));
    let denied_handles = job_handles(denied.inputs(case.handle(), None));
    let denied_job = (denied_handles.key_rotation)(denied.lock());
    (denied_job)().await;
    assert_eq!(
        denied.lock.events(),
        vec![String::from(
            "acquire:litellm_key_rotation_job:Some(600):true"
        )]
    );
    let unavailable = Fakes::new(None);
    let unavailable_handles = job_handles(unavailable.inputs(case.handle(), None));
    let unavailable_job = (unavailable_handles.key_rotation)(unavailable.lock());
    (unavailable_job)().await;
    assert_eq!(
        unavailable.lock.events(),
        vec![
            String::from("acquire:litellm_key_rotation_job:Some(600):true"),
            String::from("release:litellm_key_rotation_job"),
        ]
    );
    case.close().await;
}

#[tokio::test]
async fn handles_ui_cleanup_lock_outcomes() {
    let case = Case::new().await;
    let granted = Fakes::new(Some(true));
    let granted_handles = job_handles(granted.inputs(case.handle(), None));
    let granted_job = (granted_handles.ui_session_cleanup)(granted.lock());
    (granted_job)().await;
    assert_eq!(
        granted.lock.events(),
        vec![
            String::from("acquire:litellm_expired_ui_session_key_cleanup_job:None:true"),
            String::from("release:litellm_expired_ui_session_key_cleanup_job"),
        ]
    );
    let denied = Fakes::new(Some(false));
    let denied_handles = job_handles(denied.inputs(case.handle(), None));
    let denied_job = (denied_handles.ui_session_cleanup)(denied.lock());
    (denied_job)().await;
    assert_eq!(
        denied.lock.events(),
        vec![String::from(
            "acquire:litellm_expired_ui_session_key_cleanup_job:None:true"
        )]
    );
    let unavailable = Fakes::new(None);
    let unavailable_handles = job_handles(unavailable.inputs(case.handle(), None));
    let unavailable_job = (unavailable_handles.ui_session_cleanup)(unavailable.lock());
    (unavailable_job)().await;
    assert_eq!(
        unavailable.lock.events(),
        vec![
            String::from("acquire:litellm_expired_ui_session_key_cleanup_job:None:true"),
            String::from("release:litellm_expired_ui_session_key_cleanup_job"),
        ]
    );
    case.close().await;
}

#[tokio::test]
async fn handles_cleanup_records_skipped_disabled_without_locking() {
    let case = Case::new().await;
    let fakes = Fakes::new(Some(true));
    let cleanup = cleanup_job(fakes.cleanup_inputs(&case.handle()));
    cleanup().await;
    assert!(fakes.registry.get(RUNS_METRIC).is_some());
    assert!(fakes.lock.events().is_empty());
    assert_eq!(fakes.partitions.probe_calls.load(Ordering::SeqCst), 0);
    case.close().await;
}

#[tokio::test]
async fn handles_cleanup_malformed_environment_skips_run() {
    let fakes = Fakes::new(Some(true));
    let mut inputs = fakes.cleanup_inputs(&handle_without_database());
    inputs.environment.insert(
        String::from("SPEND_LOG_CLEANUP_BATCH_SIZE"),
        String::from("nope"),
    );
    cleanup_job(inputs)().await;
    assert!(fakes.registry.get(RUNS_METRIC).is_none());
    assert!(fakes.lock.events().is_empty());
}

#[tokio::test]
async fn handles_cleanup_granted_lock_runs_partition_maintenance() {
    let case = Case::new().await;
    let yaml =
        "{\"maximum_spend_logs_retention_period\":\"1d\",\"use_spend_logs_partitioning\":true}";
    let granted = Fakes::with_partitions(Some(true), true);
    let mut granted_inputs = granted.cleanup_inputs(&case.handle());
    granted_inputs.current_settings = current(settings_from_yaml(yaml));
    cleanup_job(granted_inputs)().await;
    assert_eq!(
        granted.lock.events(),
        vec![
            String::from("acquire:spend_log_cleanup:None:true"),
            String::from("release:spend_log_cleanup"),
        ]
    );
    assert_eq!(granted.partitions.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(granted.partitions.ensure_calls.load(Ordering::SeqCst), 1);
    assert_eq!(granted.partitions.drop_calls.load(Ordering::SeqCst), 1);
    assert!(granted.registry.get(RUNS_METRIC).is_some());
    case.close().await;
}

#[tokio::test]
async fn handles_cleanup_denied_lock_skips_partition_maintenance() {
    let case = Case::new().await;
    let yaml =
        "{\"maximum_spend_logs_retention_period\":\"1d\",\"use_spend_logs_partitioning\":true}";
    let denied = Fakes::with_partitions(Some(false), true);
    let mut denied_inputs = denied.cleanup_inputs(&case.handle());
    denied_inputs.current_settings = current(settings_from_yaml(yaml));
    cleanup_job(denied_inputs)().await;
    assert_eq!(
        denied.lock.events(),
        vec![String::from("acquire:spend_log_cleanup:None:true")]
    );
    assert_eq!(denied.partitions.probe_calls.load(Ordering::SeqCst), 0);
    assert!(denied.registry.get(RUNS_METRIC).is_some());
    case.close().await;
}

#[tokio::test]
async fn handles_cleanup_unavailable_lock_runs_without_partition_maintenance() {
    let case = Case::new().await;
    let yaml =
        "{\"maximum_spend_logs_retention_period\":\"1d\",\"use_spend_logs_partitioning\":true}";
    let unavailable = Fakes::with_partitions(None, false);
    let mut unavailable_inputs = unavailable.cleanup_inputs(&case.handle());
    unavailable_inputs.current_settings = current(settings_from_yaml(yaml));
    cleanup_job(unavailable_inputs)().await;
    assert_eq!(
        unavailable.lock.events(),
        vec![
            String::from("acquire:spend_log_cleanup:None:true"),
            String::from("release:spend_log_cleanup"),
        ]
    );
    assert_eq!(unavailable.partitions.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        unavailable.partitions.ensure_calls.load(Ordering::SeqCst),
        0
    );
    assert_eq!(unavailable.partitions.drop_calls.load(Ordering::SeqCst), 0);
    case.close().await;
}

#[tokio::test]
async fn cleanup_inputs_build_the_cleanup_job() {
    let case = Case::new().await;
    let fakes = Fakes::new(Some(true));
    let held = cleanup_job(fakes.cleanup_inputs(&case.handle()));
    let mut inputs = fakes.inputs(case.handle(), None);
    inputs.cleanup = Arc::clone(&held);
    let handles = job_handles(inputs);
    assert!(Arc::ptr_eq(&handles.cleanup, &held));
    assert!(fakes.registry.get(RUNS_METRIC).is_none());
    (handles.cleanup)().await;
    assert!(fakes.registry.get(RUNS_METRIC).is_some());
    case.close().await;
}

#[test]
fn cleanup_general_settings_deserializes_supported_scalars() {
    let yaml = concat!(
        "{",
        "\"maximum_spend_logs_cleanup_batch_size\":25,",
        "\"maximum_spend_logs_cleanup_max_batches\":\"7\",",
        "\"maximum_spend_logs_cleanup_run_budget\":false,",
        "\"maximum_spend_logs_retention_period\":\"30d\",",
        "\"maximum_health_check_retention_period\":true",
        "}"
    );
    let general = cleanup_settings_for_test(&settings_from_yaml(yaml));
    assert_eq!(
        general.batch_size,
        Some(SettingValue::Number(Number::from(25_i64)))
    );
    assert_eq!(
        general.max_batches,
        Some(SettingValue::Text(String::from("7")))
    );
    assert_eq!(general.run_budget, Some(SettingValue::Flag(false)));
    assert_eq!(
        general.spend_logs_retention,
        Some(SettingValue::Text(String::from("30d")))
    );
    assert_eq!(
        general.health_check_retention,
        Some(SettingValue::Flag(true))
    );
}

#[test]
fn shared_cleanup_clock_forwards() {
    use betterlite_db::spend_retention::batches::deadline::MonotonicClock as _;
    use betterlite_db::spend_retention::runner::clock::CleanupClock as _;

    let monotonic = Instant::now();
    let wall = chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap();
    let clock = SharedCleanupClock(Arc::new(FixedSpendCleanupClock::at(monotonic, wall)));
    assert_eq!(clock.now(), monotonic);
    assert_eq!(clock.utc_now(), wall);
}

#[test]
fn cleanup_general_settings_deserializes_nested_values_and_ignores_unknown_keys() {
    let yaml = concat!(
        "{",
        "\"maximum_spend_logs_cleanup_batch_timeout\":[1],",
        "\"maximum_autorouter_session_retention_period\":{\"days\":1},",
        "\"maximum_daily_tag_spend_retention_period\":\"14d\",",
        "\"use_spend_logs_partitioning\":true,",
        "\"unrelated_key\":\"x\"",
        "}"
    );
    let general = cleanup_settings_for_test(&settings_from_yaml(yaml));
    assert!(matches!(
        general.batch_timeout,
        Some(SettingValue::Nested(_))
    ));
    assert!(matches!(
        general.session_retention,
        Some(SettingValue::Nested(_))
    ));
    assert_eq!(
        general.tag_spend_retention,
        Some(SettingValue::Text(String::from("14d")))
    );
    assert_eq!(
        general.use_spend_logs_partitioning,
        Some(SettingValue::Flag(true))
    );
    assert_eq!(general.batch_size, None);
}

#[test]
fn cleanup_general_settings_defaults_when_empty() {
    let general = cleanup_settings_for_test(&general_settings());
    assert_eq!(general, CleanupGeneralSettings::default());
}

#[test]
fn duration_adapter_parses_specs_with_injected_clock_and_preserves_errors() {
    let adapter = DurationAdapter {
        timezone: None,
        database: TimeZoneDatabase::none(),
        clock: Arc::new(FixedSpendCleanupClock::at(Instant::now(), fixed_now())),
    };
    assert_eq!(adapter.duration_seconds("2h").unwrap(), 7200_i64);
    assert_eq!(adapter.duration_seconds("1d").unwrap(), 86_400_i64);
    assert_eq!(
        adapter.duration_seconds("1mo").unwrap(),
        31_i64 * 86_400_i64
    );
    assert!(matches!(
        adapter.duration_seconds("not-a-duration").unwrap_err(),
        JobBodyError::Duration(DurationError::InvalidFormat { .. })
    ));
}

#[tokio::test]
async fn adapters_forward_reload_row_methods() {
    let rows = RecordingRows::with_rows(
        Some(ReloadSchedule {
            interval_hours: Some(2_u32),
            reload_revision: 3_u32,
            last_run_at: None,
        }),
        Some(ConfigParamRow {
            param_name: String::from("anthropic_beta_headers"),
            param_value: JsonData::Null,
        }),
    );
    let adapter = RowsAdapter(Arc::<RecordingRows>::clone(&rows));
    assert_eq!(
        adapter
            .read_schedule()
            .await
            .unwrap()
            .unwrap()
            .reload_revision,
        3_u32
    );
    adapter.record_run(fixed_now()).await.unwrap();
    assert_eq!(
        adapter
            .read_beta_headers()
            .await
            .unwrap()
            .unwrap()
            .param_name,
        "anthropic_beta_headers"
    );
    adapter.write_beta_headers(JsonData::Null).await.unwrap();
    adapter.evict_beta_headers().await.unwrap();
    assert_eq!(rows.schedule_reads.load(Ordering::SeqCst), 1);
    assert_eq!(rows.recorded_runs.load(Ordering::SeqCst), 1);
    assert_eq!(rows.beta_reads.load(Ordering::SeqCst), 1);
    assert_eq!(rows.beta_writes.load(Ordering::SeqCst), 1);
    assert_eq!(rows.beta_evicts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn adapters_forward_spend_log_service_methods() {
    let logs = RecordingLogs::with_queued(4);
    let adapter = LogsAdapter(Arc::<RecordingLogs>::clone(&logs));
    assert_eq!(adapter.recover_parked_logs().await, 7);
    assert_eq!(adapter.queued_transactions(), 4);
    adapter.update_spend_logs().await.unwrap();
    adapter.run_spend_logs().await.unwrap();
    assert_eq!(logs.recover.load(Ordering::SeqCst), 1);
    assert_eq!(logs.update.load(Ordering::SeqCst), 1);
    assert_eq!(logs.run.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn adapters_forward_reset_phase_methods() {
    let phases = RecordingPhases::new();
    let mut adapter = PhasesAdapter(Arc::<RecordingPhases>::clone(&phases));
    adapter.run(ResetPhase::Teams).await.unwrap();
    assert_eq!(phases.calls(), vec!["teams"]);
}

#[tokio::test]
async fn adapters_forward_spend_and_tag_commit_methods() {
    let failing_pass = RecordingPass::failing();
    let pass_adapter = FlushPassAdapter(Arc::<RecordingPass>::clone(&failing_pass));
    assert!(pass_adapter.commit_spend_updates(4).await.is_err());
    assert_eq!(failing_pass.retries.lock().unwrap().clone(), vec![4_u32]);
    let tag = RecordingTag::cancelling();
    let tag_adapter = TagAdapter(Arc::<RecordingTag>::clone(&tag));
    assert!(tag_adapter.commit_daily_tag_spend(5).await.is_err());
    assert_eq!(tag.retries.lock().unwrap().clone(), vec![5_u32]);
}

#[tokio::test]
async fn adapters_forward_fallback_metric_and_alert_methods() {
    let metric = RecordingMetric::succeeding();
    let source = FallbackSourceAdapter(Arc::<RecordingMetric>::clone(&metric));
    assert_eq!(source.fallback_metric().await.unwrap(), "fallback total: 3");
    assert_eq!(metric.calls.load(Ordering::SeqCst), 1);
    let alert_sink = RecordingAlert::new();
    let sender = AlertSenderAdapter(Arc::<RecordingAlert>::clone(&alert_sink));
    let metadata: IndexMap<String, Json> = IndexMap::new();
    let alert = Alert {
        message: "hello",
        level: AlertLevel::Low,
        alert_type: AlertType::FallbackReports,
        alerting_metadata: &metadata,
        user_info: None,
        request_model: None,
        api_base: None,
        kwargs: &metadata,
    };
    sender.send_alert(alert).await.unwrap();
    assert_eq!(alert_sink.messages(), vec![String::from("hello")]);
}

#[tokio::test]
async fn shared_lock_cache_records_and_deletes_granted_owner() {
    let shared = RecordingLock::new(Some(true));
    let key = "cronjob_lock:demo";
    let cache = SharedLockCache {
        shared: Arc::<RecordingLock>::clone(&shared),
        owners: Mutex::new(BTreeMap::new()),
    };
    assert!(cache.get_owner(key).await.unwrap().is_none());
    assert!(
        cache
            .set_owner_if_absent(key, "pod-owner", 42_i64)
            .await
            .unwrap()
    );
    assert_eq!(
        cache.get_owner(key).await.unwrap(),
        Some(b"pod-owner".to_vec())
    );
    assert!(cache.compare_and_delete_script().is_none());
    assert_eq!(cache.delete(key).await.unwrap(), 1);
    assert_eq!(cache.delete(key).await.unwrap(), 0);
    assert!(cache.get_owner(key).await.unwrap().is_none());
    assert_eq!(
        shared.events(),
        vec![
            String::from("acquire:demo:Some(42):true"),
            String::from("release:demo"),
            String::from("release:demo"),
        ]
    );
}

#[tokio::test]
async fn shared_lock_cache_records_denied_owner() {
    let denied = RecordingLock::new(Some(false));
    let cache = SharedLockCache {
        shared: Arc::<RecordingLock>::clone(&denied),
        owners: Mutex::new(BTreeMap::new()),
    };
    assert!(
        !cache
            .set_owner_if_absent("cronjob_lock:demo", "pod-owner", 42_i64)
            .await
            .unwrap()
    );
    assert_eq!(
        cache.get_owner("cronjob_lock:demo").await.unwrap(),
        Some(b"another_pod".to_vec())
    );
    assert_eq!(
        denied.events(),
        vec![String::from("acquire:demo:Some(42):true")]
    );
}

#[tokio::test]
async fn shared_lock_cache_records_owner_when_lock_is_unavailable() {
    let unavailable = RecordingLock::new(None);
    let cache = SharedLockCache {
        shared: Arc::<RecordingLock>::clone(&unavailable),
        owners: Mutex::new(BTreeMap::new()),
    };
    assert!(
        cache
            .set_owner_if_absent("demo", "owner", 5_i64)
            .await
            .unwrap()
    );
    assert_eq!(
        cache.get_owner("demo").await.unwrap(),
        Some(b"owner".to_vec())
    );
    assert_eq!(
        unavailable.events(),
        vec![String::from("acquire:demo:Some(5):true")]
    );
}

#[test]
fn job_body_error_marks_only_cancelled_failures() {
    assert!(JobBodyError::Cancelled.is_cancelled());
    assert!(
        !JobBodyError::Message {
            message: String::from("failed"),
        }
        .is_cancelled()
    );
}
