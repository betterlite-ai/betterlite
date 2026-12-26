use std::collections::BTreeSet;
use std::sync::Arc;

use tokio::sync::Mutex as AsyncMutex;

use crate::cleanup_schedule::SPEND_LOG_CLEANUP_JOB_ID;
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::cleanup_schedule::ports::CleanupScheduler;
use crate::cleanup_schedule::schedule::{CleanupSchedule, cleanup_schedule_of};
use crate::deployment_sync::ports::LiveCleanupScheduler;
use crate::job_scheduler::{JobSpec, SchedulerError, SchedulerState};

use super::support::{Harness, json_value};

const SEVEN_DAYS: &str = r#"{"maximum_spend_logs_retention_period": "7d"}"#;

// a running scheduler that keeps the job ids and counts every insert the cleanup hook makes
#[derive(Default)]
struct RecordingScheduler {
    jobs: BTreeSet<String>,
    inserts: usize,
}

impl CleanupScheduler for RecordingScheduler {
    fn scheduler_state(&self) -> SchedulerState {
        SchedulerState::Running
    }

    fn has_job(&self, id: &str) -> bool {
        self.jobs.contains(id)
    }

    fn insert_job(&mut self, spec: JobSpec) -> Result<(), SchedulerError> {
        self.inserts = self.inserts.saturating_add(1);
        let _new = self.jobs.insert(spec.id);
        Ok(())
    }

    fn remove_existing_job(&mut self, id: &str) -> Result<(), SchedulerError> {
        let _removed = self.jobs.remove(id);
        Ok(())
    }
}

fn hand_over(
    harness: &Harness,
    scheduler: RecordingScheduler,
) -> Arc<AsyncMutex<RecordingScheduler>> {
    let shared = Arc::new(AsyncMutex::new(scheduler));
    let live: LiveCleanupScheduler = Arc::<AsyncMutex<RecordingScheduler>>::clone(&shared);
    let Ok(()) = harness.sync.data.effects.scheduler.set(live) else {
        panic!("the slot starts empty");
    };
    shared
}

async fn sync_row(harness: &Harness, row: &str) {
    harness
        .fakes
        .params
        .set("general_settings", json_value(row));
    let _outcome = harness.add_deployment().await;
}

async fn live_schedule(harness: &Harness) -> CleanupSchedule {
    let live = harness.state.lock().await.live_config();
    let config = live.lock().await;
    let schedule = cleanup_schedule_of(&config.general_settings);
    drop(config);
    schedule
}

async fn startup_attempt(harness: &Harness, schedule: CleanupSchedule) {
    harness.state.lock().await.cleanup = CleanupScheduleState {
        last_attempt: Some(schedule),
        reschedule_failed: false,
    };
}

fn with_startup_job() -> RecordingScheduler {
    RecordingScheduler {
        jobs: BTreeSet::from([SPEND_LOG_CLEANUP_JOB_ID.to_owned()]),
        inserts: 0,
    }
}

// the reconcile inside register_jobs sees a stopped scheduler, so the first sync after the hand-over still adds the job
#[tokio::test]
async fn a_sync_before_the_hand_over_records_nothing() {
    let harness = Harness::new();
    sync_row(&harness, SEVEN_DAYS).await;
    assert!(harness.sync.data.effects.scheduler.get().is_none());
    let recorded = harness.state.lock().await.cleanup.clone();
    assert_eq!(recorded, CleanupScheduleState::default());
    let scheduler = hand_over(&harness, RecordingScheduler::default());
    sync_row(&harness, SEVEN_DAYS).await;
    let held = scheduler.lock().await;
    assert!(held.has_job(SPEND_LOG_CLEANUP_JOB_ID));
    assert_eq!(held.inserts, 1);
}

#[tokio::test]
async fn a_stored_retention_period_adds_the_job_and_removing_it_removes_the_job() {
    let harness = Harness::new();
    let scheduler = hand_over(&harness, RecordingScheduler::default());
    sync_row(&harness, SEVEN_DAYS).await;
    assert!(scheduler.lock().await.has_job(SPEND_LOG_CLEANUP_JOB_ID));
    sync_row(&harness, "{}").await;
    let held = scheduler.lock().await;
    assert!(!held.has_job(SPEND_LOG_CLEANUP_JOB_ID));
    assert_eq!(held.inserts, 1);
}

#[tokio::test]
async fn an_unchanged_row_after_the_startup_attempt_adds_nothing() {
    let harness = Harness::new();
    sync_row(&harness, SEVEN_DAYS).await;
    startup_attempt(&harness, live_schedule(&harness).await).await;
    let scheduler = hand_over(&harness, with_startup_job());
    sync_row(&harness, SEVEN_DAYS).await;
    let held = scheduler.lock().await;
    assert!(held.has_job(SPEND_LOG_CLEANUP_JOB_ID));
    assert_eq!(held.inserts, 0);
}

// the first sync compares against the attempt start recorded, not against the settings the row left in place
#[tokio::test]
async fn a_row_past_the_startup_attempt_reschedules_the_job() {
    let harness = Harness::new();
    let before_the_row = live_schedule(&harness).await;
    sync_row(&harness, SEVEN_DAYS).await;
    startup_attempt(&harness, before_the_row).await;
    let scheduler = hand_over(&harness, with_startup_job());
    sync_row(&harness, SEVEN_DAYS).await;
    assert_eq!(scheduler.lock().await.inserts, 1);
    let recorded = harness.state.lock().await.cleanup.last_attempt.clone();
    let applied = live_schedule(&harness).await;
    assert_eq!(recorded, Some(applied));
}
