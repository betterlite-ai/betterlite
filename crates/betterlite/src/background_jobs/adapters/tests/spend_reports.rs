use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_server::alerting::spend_report_jobs::{
    MONTHLY_SPEND_REPORT_JOB_ID, SpendJobSchedule, SpendJobSettings, SpendJobTarget,
    USER_SPEND_ALERTS_JOB_ID, WEEKLY_SPEND_REPORT_JOB_ID,
};
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::{Instant, advance, timeout};
use tokio_util::task::TaskTracker;

use super::super::spend_reports::{SpendReports, SpendReportsParts};
use super::support::{LockCall, RecordingSpendLock, fixed_clock, lock};
use crate::background_jobs::ports::{SpendLockManager, SpendReportSpawner};

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReportCall {
    Weekly(String),
    Monthly,
    User(bool),
}

struct RecordingTarget {
    calls: Mutex<Vec<ReportCall>>,
    called: Notify,
}

impl RecordingTarget {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            called: Notify::new(),
        }
    }

    fn calls(&self) -> Vec<ReportCall> {
        lock(&self.calls).clone()
    }

    async fn called(&self) {
        self.called.notified().await;
    }
}

#[async_trait]
impl SpendJobTarget for RecordingTarget {
    async fn weekly_spend_report(&self, time_range: &str) {
        lock(&self.calls).push(ReportCall::Weekly(time_range.to_owned()));
        self.called.notify_one();
    }

    async fn monthly_spend_report(&self) {
        lock(&self.calls).push(ReportCall::Monthly);
        self.called.notify_one();
    }

    async fn user_spend_alerts(&self, has_database: bool) {
        lock(&self.calls).push(ReportCall::User(has_database));
        self.called.notify_one();
    }
}

struct Fixture {
    tasks: TaskTracker,
    target: Arc<RecordingTarget>,
    lock_port: Arc<RecordingSpendLock>,
}

impl Fixture {
    fn new(lock_answer: Option<bool>) -> Self {
        Self {
            tasks: TaskTracker::new(),
            target: Arc::new(RecordingTarget::new()),
            lock_port: Arc::new(RecordingSpendLock::new(lock_answer)),
        }
    }

    fn reports(&self, has_database: bool, now: &str) -> SpendReports {
        let lock_manager: Arc<dyn SpendLockManager> = Arc::clone(&self.lock_port);
        let target: Arc<dyn SpendJobTarget> = Arc::clone(&self.target);
        SpendReports::new(SpendReportsParts {
            tasks: self.tasks.clone(),
            lock: lock_manager,
            target,
            has_database,
            clock: fixed_clock(now),
        })
    }

    async fn shutdown(self) {
        let _closed = self.tasks.close();
        self.tasks.wait().await;
    }
}

fn job(
    id: &'static str,
    schedule: SpendJobSchedule,
    lock_ttl_seconds: u64,
    first_run_delay_seconds: Option<u64>,
) -> SpendJobSettings {
    SpendJobSettings {
        id,
        schedule,
        lock_ttl_seconds,
        first_run_delay_seconds,
    }
}

fn lock_call(id: &'static str, ttl: u64) -> LockCall {
    LockCall {
        job_id: String::from(id),
        ttl: Some(i64::try_from(ttl).unwrap()),
        allow_reentrant: false,
    }
}

async fn settle() {
    for _step in 0..5_u8 {
        yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn weekly_job_runs_on_the_task_tracker() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(7),
        601_200,
        Some(0),
    );
    SpendReportSpawner::spawn(&reports, weekly);
    timeout(Duration::from_secs(10), fixture.target.called())
        .await
        .unwrap();
    assert_eq!(
        fixture.target.calls(),
        vec![ReportCall::Weekly(String::from("7d"))]
    );
    assert_eq!(
        fixture.lock_port.calls(),
        vec![lock_call(WEEKLY_SPEND_REPORT_JOB_ID, 601_200)]
    );
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_denied_lock_skips_the_report() {
    let fixture = Fixture::new(Some(false));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(7),
        601_200,
        Some(0),
    );
    SpendReportSpawner::spawn(&reports, weekly);
    timeout(Duration::from_secs(10), fixture.lock_port.acquired())
        .await
        .unwrap();
    settle().await;
    assert!(fixture.target.calls().is_empty());
    assert_eq!(fixture.lock_port.calls().len(), 1);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn monthly_job_waits_for_the_first_of_next_month() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-03-15T12:00:00Z");
    let monthly = job(
        MONTHLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::MonthlyOnFirstDay,
        3_600,
        None,
    );
    SpendReportSpawner::spawn(&reports, monthly);
    settle().await;
    advance(Duration::from_secs(1_425_599)).await;
    settle().await;
    assert!(fixture.target.calls().is_empty());
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::Monthly]);
    assert_eq!(
        fixture.lock_port.calls(),
        vec![lock_call(MONTHLY_SPEND_REPORT_JOB_ID, 3_600)]
    );
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn monthly_delay_rolls_over_december_into_january() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-12-31T23:00:00Z");
    let monthly = job(
        MONTHLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::MonthlyOnFirstDay,
        3_600,
        None,
    );
    SpendReportSpawner::spawn(&reports, monthly);
    settle().await;
    advance(Duration::from_secs(3_599)).await;
    settle().await;
    assert!(fixture.target.calls().is_empty());
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::Monthly]);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn weekly_schedule_waits_for_its_first_run() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(3),
        255_600,
        None,
    );
    SpendReportSpawner::spawn(&reports, weekly);
    settle().await;
    advance(Duration::from_secs(259_199)).await;
    settle().await;
    assert!(fixture.target.calls().is_empty());
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(
        fixture.target.calls(),
        vec![ReportCall::Weekly(String::from("3d"))]
    );
    assert_eq!(
        fixture.lock_port.calls(),
        vec![lock_call(WEEKLY_SPEND_REPORT_JOB_ID, 255_600)]
    );
    fixture.shutdown().await;
}

async fn check_user_interval(has_database: bool) {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(has_database, "2026-11-18T00:00:00Z");
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(30),
        60,
        None,
    );
    SpendReportSpawner::spawn(&reports, user);
    settle().await;
    advance(Duration::from_secs(29)).await;
    settle().await;
    assert!(fixture.target.calls().is_empty());
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(has_database)]);
    assert_eq!(
        fixture.lock_port.calls(),
        vec![lock_call(USER_SPEND_ALERTS_JOB_ID, 60)]
    );
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn user_spend_alerts_follow_the_configured_interval() {
    check_user_interval(true).await;
    check_user_interval(false).await;
}

#[tokio::test(start_paused = true)]
async fn first_run_delay_overrides_the_schedule() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(3_600),
        3_540,
        Some(5),
    );
    SpendReportSpawner::spawn(&reports, user);
    settle().await;
    advance(Duration::from_secs(4)).await;
    settle().await;
    assert!(fixture.target.calls().is_empty());
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    assert_eq!(
        fixture.lock_port.calls(),
        vec![lock_call(USER_SPEND_ALERTS_JOB_ID, 3_540)]
    );
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_closed_tracker_stops_the_wait_before_the_job_fires() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(30),
        60,
        None,
    );
    SpendReportSpawner::spawn(&reports, user);
    settle().await;
    let started = Instant::now();
    let _closed = fixture.tasks.close();
    fixture.tasks.wait().await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(fixture.target.calls().is_empty());
    assert!(fixture.lock_port.calls().is_empty());
}
