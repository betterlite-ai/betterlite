use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

use betterlite_config::sections::prometheus_budget_refresh::Settings as PrometheusBudgetSettings;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{
    LockCache, LockCacheError, LockScript, NoPodLockEventSink, PodLockManager,
};
use betterlite_server_management::jobs::ptu::PTU_ROLLUP_SCHEDULE;
use betterlite_server_management::ui_session_cleanup::CLEANUP_JOB_NAME;
use chrono::TimeDelta;
use uuid::Uuid;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::ports::{
    SpendExportKind, SpendExportSetup, SpendLockManager, VantageSetup,
};
use crate::background_jobs::register::register_on;
use crate::background_jobs::{
    KEY_ROTATION_JOB_ID, PROMETHEUS_BUDGET_JOB_ID, SPEND_CAPTURE_CHECK_JOB_ID,
};
use crate::job_scheduler::SchedulerError;
use crate::scheduled_job_stagger::{NextRunTime, Trigger as _};

use super::support::{
    FixedRng, assert_before, capture_logs, harness, harness_with, origin, period, register,
    registered, store,
};

#[derive(Default)]
struct FakeLockCache {
    owners: Mutex<BTreeMap<String, String>>,
}

impl LockCache for FakeLockCache {
    fn get_owner(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, LockCacheError>> + Send {
        let owners = self.owners.lock().unwrap();
        ready(Ok(owners.get(key).map(|owner| owner.as_bytes().to_vec())))
    }

    fn set_owner_if_absent(
        &self,
        key: &str,
        owner: &str,
        _ttl_seconds: i64,
    ) -> impl Future<Output = Result<bool, LockCacheError>> + Send {
        let mut owners = self.owners.lock().unwrap();
        if owners.contains_key(key) {
            return ready(Ok(false));
        }
        owners.insert(key.to_owned(), owner.to_owned());
        drop(owners);
        ready(Ok(true))
    }

    fn delete(&self, key: &str) -> impl Future<Output = Result<i64, LockCacheError>> + Send {
        let mut owners = self.owners.lock().unwrap();
        let removed = owners.remove(key).is_some();
        drop(owners);
        ready(Ok(i64::from(removed)))
    }

    fn compare_and_delete_script(&self) -> Option<Arc<dyn LockScript>> {
        None
    }
}

fn pod_id() -> PodId {
    let uuid = Uuid::try_parse("00000000-0000-4000-8000-000000000000").unwrap();
    PodId::try_from(uuid).unwrap()
}

#[tokio::test]
async fn the_spend_lock_adapter_delegates_to_the_one_pod_lock_manager() {
    let cache = Arc::new(FakeLockCache::default());
    let manager = PodLockManager::new(
        Some(Arc::clone(&cache)),
        60,
        Arc::new(NoPodLockEventSink),
        pod_id(),
    );
    let lock: &dyn SpendLockManager = &manager;
    assert_eq!(
        Some(true),
        lock.acquire_lock("weekly_spend_report_job", Some(300), false)
            .await
    );
    assert_eq!(
        Some(false),
        lock.acquire_lock("weekly_spend_report_job", Some(300), false)
            .await
    );
    lock.release_lock("weekly_spend_report_job").await;
    assert!(cache.owners.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn exports_register_focus_and_mavvrik_by_default() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job("focus_export_job").is_some());
    assert!(
        scheduler
            .inner
            .get_job("mavvrik_focus_export_job")
            .is_some()
    );
    assert!(scheduler.inner.get_job("cloudzero_export_job").is_none());
    assert_eq!(Some(60), period(&scheduler, "focus_export_job"));
    assert_eq!(Some(60), period(&scheduler, "mavvrik_focus_export_job"));
    assert_before(
        &harness.events,
        "exports:setup",
        "exports:job:focus_export_job",
    );
    assert_before(
        &harness.events,
        "insert:focus_export_job",
        "exports:job:mavvrik_focus_export_job",
    );
    assert_before(
        &harness.events,
        "exports:job:mavvrik_focus_export_job",
        "insert:mavvrik_focus_export_job",
    );
}

#[tokio::test(start_paused = true)]
async fn cloudzero_is_registered_before_focus_when_configured() {
    let harness = harness();
    harness.exports.configure(
        SpendExportSetup {
            cloudzero: true,
            vantage: VantageSetup::Absent,
        },
        &[
            SpendExportKind::CloudZero,
            SpendExportKind::Focus,
            SpendExportKind::Mavvrik,
        ],
    );
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job("cloudzero_export_job").is_some());
    assert_before(
        &harness.events,
        "insert:cloudzero_export_job",
        "exports:job:focus_export_job",
    );
}

#[tokio::test(start_paused = true)]
async fn vantage_registers_from_the_database_when_only_stored_there() {
    let harness = harness();
    harness.exports.configure(
        SpendExportSetup {
            cloudzero: false,
            vantage: VantageSetup::InDatabase,
        },
        &[
            SpendExportKind::Focus,
            SpendExportKind::Vantage,
            SpendExportKind::Mavvrik,
        ],
    );
    let scheduler = registered(&harness, 0).await;
    assert!(
        scheduler
            .inner
            .get_job("vantage_export_usage_data")
            .is_some()
    );
    assert_before(
        &harness.events,
        "exports:vantage_from_db",
        "exports:job:vantage_export_usage_data",
    );
    assert_before(
        &harness.events,
        "insert:vantage_export_usage_data",
        "exports:job:mavvrik_focus_export_job",
    );
}

#[tokio::test(start_paused = true)]
async fn vantage_in_the_configuration_skips_the_database_registration() {
    let harness = harness();
    harness.exports.configure(
        SpendExportSetup {
            cloudzero: false,
            vantage: VantageSetup::InConfigAndDatabase,
        },
        &[
            SpendExportKind::Focus,
            SpendExportKind::Vantage,
            SpendExportKind::Mavvrik,
        ],
    );
    let scheduler = registered(&harness, 0).await;
    assert!(
        scheduler
            .inner
            .get_job("vantage_export_usage_data")
            .is_some()
    );
    assert_eq!(None, harness.events.position("exports:vantage_from_db"));
}

#[tokio::test(start_paused = true)]
async fn the_prometheus_budget_job_needs_the_flag_and_a_refresh_job() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(PROMETHEUS_BUDGET_JOB_ID).is_none());
    let mut flagged = harness_with(&[]);
    flagged.prometheus = PrometheusBudgetSettings {
        initialize_budget_metrics: true,
        refresh_interval_minutes: 5,
    };
    let flagged_scheduler = registered(&flagged, 0).await;
    assert!(
        flagged_scheduler
            .inner
            .get_job(PROMETHEUS_BUDGET_JOB_ID)
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn the_prometheus_budget_job_uses_the_configured_interval() {
    let mut harness = harness();
    harness.prometheus = PrometheusBudgetSettings {
        initialize_budget_metrics: true,
        refresh_interval_minutes: 5,
    };
    let refresh = harness.tick("prometheus_budget");
    harness.prometheus_refresh = Some(refresh);
    let scheduler = registered(&harness, 0).await;
    let spec = &scheduler.specs[PROMETHEUS_BUDGET_JOB_ID];
    assert!(spec.replace_existing);
    assert_eq!(None, spec.misfire_grace_seconds);
    assert_eq!(Some(300), period(&scheduler, PROMETHEUS_BUDGET_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn a_negative_prometheus_budget_interval_is_refused() {
    let mut harness = harness();
    harness.prometheus = PrometheusBudgetSettings {
        initialize_budget_metrics: true,
        refresh_interval_minutes: -1,
    };
    let refresh = harness.tick("prometheus_budget");
    harness.prometheus_refresh = Some(refresh);
    let (_, outcome) = register(&harness, 0).await;
    let Some(BackgroundJobError::InvalidInterval { name, value }) = outcome.err() else {
        panic!("expected an invalid interval error");
    };
    assert_eq!("prometheus_budget_metrics_refresh_interval_minutes", name);
    assert_eq!(-1, value);
}

#[tokio::test(start_paused = true)]
async fn key_rotation_is_off_without_the_flag() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(KEY_ROTATION_JOB_ID).is_none());
}

#[tokio::test(start_paused = true)]
async fn key_rotation_registers_with_the_default_interval() {
    let mut harness = harness();
    harness
        .environment
        .insert("LITELLM_KEY_ROTATION_ENABLED".to_owned(), "true".to_owned());
    let scheduler = registered(&harness, 0).await;
    let spec = &scheduler.specs[KEY_ROTATION_JOB_ID];
    assert!(!spec.replace_existing);
    assert_eq!(None, spec.misfire_grace_seconds);
    assert_eq!(Some(86_400), period(&scheduler, KEY_ROTATION_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn key_rotation_uses_the_environment_interval() {
    let mut harness = harness();
    harness
        .environment
        .insert("LITELLM_KEY_ROTATION_ENABLED".to_owned(), "true".to_owned());
    harness.environment.insert(
        "LITELLM_KEY_ROTATION_CHECK_INTERVAL_SECONDS".to_owned(),
        "120".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(120), period(&scheduler, KEY_ROTATION_JOB_ID));
}

#[tokio::test(start_paused = true)]
async fn a_negative_key_rotation_interval_skips_the_job_and_keeps_starting() {
    let mut harness = harness();
    harness
        .environment
        .insert("LITELLM_KEY_ROTATION_ENABLED".to_owned(), "true".to_owned());
    harness.environment.insert(
        "LITELLM_KEY_ROTATION_CHECK_INTERVAL_SECONDS".to_owned(),
        "-5".to_owned(),
    );
    let (logs, _guard) = capture_logs();
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(KEY_ROTATION_JOB_ID).is_none());
    assert!(
        scheduler
            .inner
            .get_job(SPEND_CAPTURE_CHECK_JOB_ID)
            .is_some()
    );
    assert!(harness.events.position("start").is_some());
    assert!(logs.contents().contains(
        "Failed to setup key rotation job: LITELLM_KEY_ROTATION_CHECK_INTERVAL_SECONDS=-5 is not a usable number of seconds"
    ));
}

#[tokio::test(start_paused = true)]
async fn a_negative_ui_session_cleanup_interval_skips_the_job_and_keeps_starting() {
    let mut harness = harness();
    harness.environment.insert(
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED".to_owned(),
        "true".to_owned(),
    );
    harness.environment.insert(
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_INTERVAL_SECONDS".to_owned(),
        "-1".to_owned(),
    );
    let (logs, _guard) = capture_logs();
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(CLEANUP_JOB_NAME).is_none());
    assert!(
        scheduler
            .inner
            .get_job(SPEND_CAPTURE_CHECK_JOB_ID)
            .is_some()
    );
    assert!(harness.events.position("start").is_some());
    assert!(logs.contents().contains(
        "Failed to setup expired UI session key cleanup job: LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_INTERVAL_SECONDS=-1 is not a usable number of seconds"
    ));
}

#[tokio::test(start_paused = true)]
async fn key_rotation_is_off_with_an_explicit_false() {
    let mut harness = harness();
    harness.environment.insert(
        "LITELLM_KEY_ROTATION_ENABLED".to_owned(),
        "false".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(KEY_ROTATION_JOB_ID).is_none());
    assert!(
        scheduler
            .inner
            .get_job(SPEND_CAPTURE_CHECK_JOB_ID)
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn ui_session_cleanup_is_off_with_an_explicit_false() {
    let mut harness = harness();
    harness.environment.insert(
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED".to_owned(),
        "false".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    assert!(scheduler.inner.get_job(CLEANUP_JOB_NAME).is_none());
    assert!(
        scheduler
            .inner
            .get_job(SPEND_CAPTURE_CHECK_JOB_ID)
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn the_ui_session_cleanup_job_uses_its_own_id_and_no_replacement() {
    let mut harness = harness();
    harness.environment.insert(
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED".to_owned(),
        "true".to_owned(),
    );
    harness.environment.insert(
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_INTERVAL_SECONDS".to_owned(),
        "120".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    let spec = &scheduler.specs[CLEANUP_JOB_NAME];
    assert!(!spec.replace_existing);
    assert_eq!(None, spec.misfire_grace_seconds);
    assert_eq!(Some(120), period(&scheduler, CLEANUP_JOB_NAME));
}

#[tokio::test(start_paused = true)]
async fn the_ui_session_cleanup_job_uses_the_default_interval() {
    let mut harness = harness();
    harness.environment.insert(
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED".to_owned(),
        "true".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    assert_eq!(Some(86_400), period(&scheduler, CLEANUP_JOB_NAME));
}

#[tokio::test(start_paused = true)]
async fn the_capture_rate_job_registers_with_its_cron_and_first_run() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    let spec = &scheduler.specs[SPEND_CAPTURE_CHECK_JOB_ID];
    assert!(spec.replace_existing);
    assert_eq!(Some(3_600), spec.misfire_grace_seconds);
    assert_eq!(None, period(&scheduler, SPEND_CAPTURE_CHECK_JOB_ID));
    let trigger = scheduler
        .inner
        .get_job(SPEND_CAPTURE_CHECK_JOB_ID)
        .unwrap()
        .trigger;
    let cron_fire = origin()
        .checked_add_signed(TimeDelta::seconds(4_500))
        .unwrap();
    assert_eq!(Some(cron_fire), trigger.next_fire_time(None, origin()));
    let first_run = origin().checked_add_signed(TimeDelta::minutes(2)).unwrap();
    assert_eq!(NextRunTime::Explicit(Some(first_run)), spec.next_run_time);
}

#[tokio::test(start_paused = true)]
async fn the_capture_rate_job_reads_the_settings_on_every_run() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    let spec = &scheduler.specs[SPEND_CAPTURE_CHECK_JOB_ID];
    let run = Arc::clone(&spec.run);
    run().await;
    let configured = store(&[(
        "spend_capture_rate_check",
        serde_json::from_str(r#"{"threshold": 0.5}"#).unwrap(),
    )]);
    *harness.live_settings.lock().unwrap() = configured;
    run().await;
    let runs = harness.capture.runs();
    assert_eq!(2, runs.len());
    assert!(runs[0].0.is_none());
    assert!(runs[1].0.is_some());
}

#[tokio::test(start_paused = true)]
async fn an_invalid_live_capture_rate_setting_is_logged_and_skipped() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    let invalid = store(&[(
        "spend_capture_rate_check",
        serde_json::from_str(r#"{"threshold": 2}"#).unwrap(),
    )]);
    *harness.live_settings.lock().unwrap() = invalid;
    let spec = &scheduler.specs[SPEND_CAPTURE_CHECK_JOB_ID];
    let run = Arc::clone(&spec.run);
    let (logs, _guard) = capture_logs();
    run().await;
    assert!(harness.capture.runs().is_empty());
    assert!(logs.contents().contains("spend capture rate check failed:"));
}

#[tokio::test(start_paused = true)]
async fn an_invalid_capture_rate_setting_stops_registration() {
    let harness = harness_with(&[(
        "spend_capture_rate_check",
        serde_json::from_str(r#"{"threshold": 2}"#).unwrap(),
    )]);
    let (_, outcome) = register(&harness, 0).await;
    assert!(matches!(outcome, Err(BackgroundJobError::CaptureRate(_))));
}

#[tokio::test(start_paused = true)]
async fn the_ptu_rollup_is_skipped_without_attribution() {
    let harness = harness();
    let scheduler = registered(&harness, 0).await;
    assert!(harness.events.position("ptu:registration").is_some());
    assert!(scheduler.inner.get_job(PTU_ROLLUP_SCHEDULE.id).is_none());
}

#[tokio::test(start_paused = true)]
async fn the_ptu_rollup_registers_its_cron_and_runs() {
    let harness = harness();
    harness.ptu.enable();
    let scheduler = registered(&harness, 0).await;
    let spec = &scheduler.specs[PTU_ROLLUP_SCHEDULE.id];
    assert!(spec.replace_existing);
    assert_eq!(None, spec.misfire_grace_seconds);
    assert_eq!(None, period(&scheduler, PTU_ROLLUP_SCHEDULE.id));
    let run = Arc::clone(&spec.run);
    run().await;
    assert!(harness.events.position("ptu:run").is_some());
}

#[tokio::test(start_paused = true)]
async fn every_locking_job_shares_the_one_lock() {
    let mut harness = harness();
    harness.slack_enabled = true;
    harness.environment.insert(
        "PROMETHEUS_URL".to_owned(),
        "http://prometheus:9090".to_owned(),
    );
    harness
        .environment
        .insert("LITELLM_KEY_ROTATION_ENABLED".to_owned(), "true".to_owned());
    harness.environment.insert(
        "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED".to_owned(),
        "true".to_owned(),
    );
    let scheduler = registered(&harness, 0).await;
    let entries = harness.locks.entries();
    let names: Vec<&str> = entries.iter().map(|(name, _lock)| name.as_str()).collect();
    assert!(names.contains(&"budget_reset"));
    assert!(names.contains(&"fallback_stats"));
    assert!(names.contains(&"key_rotation"));
    assert!(names.contains(&"ui_session_cleanup"));
    assert!(
        entries
            .iter()
            .all(|(_name, lock)| Arc::ptr_eq(lock, &harness.lock))
    );
    let spec = &scheduler.specs[SPEND_CAPTURE_CHECK_JOB_ID];
    let run = Arc::clone(&spec.run);
    run().await;
    let runs = harness.capture.runs();
    assert_eq!(1, runs.len());
    assert!(Arc::ptr_eq(&runs[0].1, &harness.lock));
}

#[tokio::test(start_paused = true)]
async fn a_second_registration_rejects_a_job_without_replace_existing() {
    let mut harness = harness();
    harness
        .environment
        .insert("LITELLM_KEY_ROTATION_ENABLED".to_owned(), "true".to_owned());
    let (mut scheduler, first) = register(&harness, 0).await;
    first.unwrap();
    let inputs = harness.inputs();
    let mut rng = FixedRng(0);
    let second = register_on(&mut scheduler, &inputs, &mut rng).await;
    let Some(BackgroundJobError::Scheduler(SchedulerError::ConflictingId { id })) = second.err()
    else {
        panic!("expected a conflicting id error");
    };
    assert_eq!(KEY_ROTATION_JOB_ID, id);
}
