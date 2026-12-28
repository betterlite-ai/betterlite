use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_server::alerting::spend_report_jobs::{
    MONTHLY_SPEND_REPORT_JOB_ID, SpendJobSchedule, SpendJobSettings, SpendJobTarget,
    USER_SPEND_ALERTS_JOB_ID, WEEKLY_SPEND_REPORT_JOB_ID,
};
use chrono::{DateTime, Local, TimeDelta, TimeZone as _, Utc};
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::{Instant, advance, sleep, timeout};
use tokio_util::task::TaskTracker;

use super::super::spend_reports::{SpendReports, SpendReportsParts};
use super::support::{LockCall, RecordingSpendLock, lock, utc};
use crate::background_jobs::ports::{SpendLockManager, SpendReportSpawner};
use crate::config_boot::test_support::capture_logs;
use crate::job_scheduler::Clock;
use crate::job_scheduler::env::JobDefaults;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReportCall {
    Weekly(String),
    Monthly,
    User(bool),
}

struct Gate {
    started: Notify,
    release: Notify,
}

struct RecordingTarget {
    calls: Mutex<Vec<ReportCall>>,
    gate: Option<Arc<Gate>>,
    delay: Option<Duration>,
}

impl RecordingTarget {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            gate: None,
            delay: None,
        }
    }

    fn gated(gate: Arc<Gate>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            gate: Some(gate),
            delay: None,
        }
    }

    fn delayed(delay: Duration) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            gate: None,
            delay: Some(delay),
        }
    }

    fn calls(&self) -> Vec<ReportCall> {
        lock(&self.calls).clone()
    }

    async fn record(&self, call: ReportCall) {
        lock(&self.calls).push(call);
        if let Some(delay) = self.delay {
            sleep(delay).await;
        }
        if let Some(gate) = &self.gate {
            gate.started.notify_one();
            gate.release.notified().await;
        }
    }
}

#[async_trait]
impl SpendJobTarget for RecordingTarget {
    async fn weekly_spend_report(&self, time_range: &str) {
        self.record(ReportCall::Weekly(time_range.to_owned())).await;
    }

    async fn monthly_spend_report(&self) {
        self.record(ReportCall::Monthly).await;
    }

    async fn user_spend_alerts(&self, has_database: bool) {
        self.record(ReportCall::User(has_database)).await;
    }
}

struct ReportClock {
    origin: DateTime<Utc>,
    started: Instant,
    correction: Arc<Mutex<TimeDelta>>,
}

impl Clock for ReportClock {
    fn now(&self) -> DateTime<Utc> {
        let elapsed = TimeDelta::from_std(self.started.elapsed()).unwrap();
        self.origin
            .checked_add_signed(elapsed)
            .unwrap()
            .checked_add_signed(*lock(&self.correction))
            .unwrap()
    }
}

struct Fixture {
    correction: Arc<Mutex<TimeDelta>>,
    tasks: TaskTracker,
    target: Arc<RecordingTarget>,
    lock_port: Arc<RecordingSpendLock>,
    gate: Option<Arc<Gate>>,
}

impl Fixture {
    fn new(lock_answer: Option<bool>) -> Self {
        Self::with_target(lock_answer, RecordingTarget::new(), None)
    }

    fn gated(lock_answer: Option<bool>) -> Self {
        let gate = Arc::new(Gate {
            started: Notify::new(),
            release: Notify::new(),
        });
        let target = RecordingTarget::gated(Arc::clone(&gate));
        Self::with_target(lock_answer, target, Some(gate))
    }

    fn slowed(lock_answer: Option<bool>, delay: Duration) -> Self {
        Self::with_target(lock_answer, RecordingTarget::delayed(delay), None)
    }

    fn with_target(
        lock_answer: Option<bool>,
        target: RecordingTarget,
        gate: Option<Arc<Gate>>,
    ) -> Self {
        Self {
            correction: Arc::new(Mutex::new(TimeDelta::zero())),
            tasks: TaskTracker::new(),
            target: Arc::new(target),
            lock_port: Arc::new(RecordingSpendLock::new(lock_answer)),
            gate,
        }
    }

    fn reports(&self, has_database: bool, now: &str) -> SpendReports {
        self.reports_with(
            has_database,
            now,
            disabled_stagger(),
            default_job_defaults(),
        )
    }

    fn reports_with(
        &self,
        has_database: bool,
        now: &str,
        stagger: StaggerSettings,
        defaults: JobDefaults,
    ) -> SpendReports {
        let lock_manager: Arc<dyn SpendLockManager> =
            Arc::<RecordingSpendLock>::clone(&self.lock_port);
        let target: Arc<dyn SpendJobTarget> = Arc::<RecordingTarget>::clone(&self.target);
        SpendReports::new(SpendReportsParts {
            tasks: self.tasks.clone(),
            lock: lock_manager,
            target,
            has_database,
            clock: Arc::new(ReportClock {
                origin: utc(now),
                started: Instant::now(),
                correction: Arc::clone(&self.correction),
            }),
            stagger,
            identity: String::from("b10290-test-pod"),
            defaults,
        })
    }

    async fn shutdown(self) {
        let _closed = self.tasks.close();
        self.tasks.wait().await;
    }
}

fn disabled_stagger() -> StaggerSettings {
    StaggerSettings {
        enabled: false,
        window_seconds: 300,
        identity: None,
        offsets: BTreeMap::new(),
    }
}

fn default_job_defaults() -> JobDefaults {
    JobDefaults {
        coalesce: true,
        misfire_grace_seconds: 3600,
        max_instances: 1,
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

fn fixture_gate(fixture: &Fixture) -> Arc<Gate> {
    Arc::clone(
        fixture
            .gate
            .as_ref()
            .expect("the gated fixture holds a gate"),
    )
}

#[tokio::test(start_paused = true)]
async fn weekly_job_runs_on_the_task_tracker() {
    let fixture = Fixture::gated(Some(true));
    let gate = fixture_gate(&fixture);
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(7),
        601_200,
        Some(1),
    );
    SpendReportSpawner::spawn(&reports, weekly);
    settle().await;
    assert!(fixture.target.calls().is_empty());
    assert!(fixture.lock_port.calls().is_empty());
    advance(Duration::from_secs(1)).await;
    settle().await;
    gate.started.notified().await;
    assert_eq!(
        fixture.target.calls(),
        vec![ReportCall::Weekly(String::from("7d"))]
    );
    assert_eq!(
        fixture.lock_port.calls(),
        vec![lock_call(WEEKLY_SPEND_REPORT_JOB_ID, 601_200)]
    );
    let _closed = fixture.tasks.close();
    advance(Duration::from_secs(2)).await;
    settle().await;
    let mut waiting = Box::pin(fixture.tasks.wait());
    let pending = timeout(Duration::from_millis(10), &mut waiting).await;
    assert!(
        pending.is_err(),
        "the tracker wait must stay pending while the report is blocked"
    );
    gate.release.notify_one();
    waiting.await;
}

#[tokio::test(start_paused = true)]
async fn a_denied_lock_skips_the_report() {
    let fixture = Fixture::new(Some(false));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(7),
        601_200,
        Some(1),
    );
    SpendReportSpawner::spawn(&reports, weekly);
    settle().await;
    assert!(fixture.lock_port.calls().is_empty());
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert!(fixture.target.calls().is_empty());
    assert_eq!(fixture.lock_port.calls().len(), 1);
    fixture.shutdown().await;
}

fn before_april() -> String {
    Local
        .with_ymd_and_hms(2026, 4, 1, 0, 0, 0)
        .unwrap()
        .checked_sub_signed(TimeDelta::seconds(1_425_600))
        .unwrap()
        .to_rfc3339()
}

#[tokio::test(start_paused = true)]
async fn monthly_job_waits_for_the_first_of_next_month() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, &before_april());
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
    let origin = Local.with_ymd_and_hms(2026, 12, 31, 23, 0, 0).unwrap();
    let reports = fixture.reports(true, &origin.to_rfc3339());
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
async fn monthly_job_applies_an_explicit_stagger_offset() {
    let fixture = Fixture::new(Some(true));
    let mut offsets = BTreeMap::new();
    let _previous = offsets.insert(String::from(MONTHLY_SPEND_REPORT_JOB_ID), 60_i64);
    let stagger = StaggerSettings {
        enabled: true,
        window_seconds: 300,
        identity: None,
        offsets,
    };
    let reports = fixture.reports_with(true, &before_april(), stagger, default_job_defaults());
    let monthly = job(
        MONTHLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::MonthlyOnFirstDay,
        3_600,
        None,
    );
    SpendReportSpawner::spawn(&reports, monthly);
    settle().await;
    advance(Duration::from_secs(1_425_659)).await;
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
async fn monthly_job_ignores_offsets_when_staggering_is_disabled() {
    let fixture = Fixture::new(Some(true));
    let mut offsets = BTreeMap::new();
    let _previous = offsets.insert(String::from(MONTHLY_SPEND_REPORT_JOB_ID), 60_i64);
    let stagger = StaggerSettings {
        enabled: false,
        window_seconds: 300,
        identity: None,
        offsets,
    };
    let reports = fixture.reports_with(true, &before_april(), stagger, default_job_defaults());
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
async fn the_next_interval_anchors_to_the_previous_scheduled_fire() {
    let fixture = Fixture::slowed(Some(true), Duration::from_secs(5));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(30),
        60,
        Some(1),
    );
    SpendReportSpawner::spawn(&reports, user);
    settle().await;
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    advance(Duration::from_secs(29)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    assert_eq!(
        fixture.lock_port.calls(),
        vec![lock_call(USER_SPEND_ALERTS_JOB_ID, 60)]
    );
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(
        fixture.target.calls(),
        vec![ReportCall::User(true), ReportCall::User(true)]
    );
    assert_eq!(
        fixture.lock_port.calls(),
        vec![
            lock_call(USER_SPEND_ALERTS_JOB_ID, 60),
            lock_call(USER_SPEND_ALERTS_JOB_ID, 60)
        ]
    );
    advance(Duration::from_secs(5)).await;
    settle().await;
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_running_report_hits_the_instance_limit_on_the_next_fire() {
    let (logs, _guard) = capture_logs();
    let fixture = Fixture::gated(Some(true));
    let gate = fixture_gate(&fixture);
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(30),
        60,
        Some(1),
    );
    SpendReportSpawner::spawn(&reports, user);
    settle().await;
    advance(Duration::from_secs(1)).await;
    settle().await;
    gate.started.notified().await;
    advance(Duration::from_secs(30)).await;
    settle().await;
    assert_eq!(fixture.target.calls().len(), 1);
    assert_eq!(fixture.lock_port.calls().len(), 1);
    assert!(
        logs.contents().contains(
            "Execution of job user_spend_alerts_job skipped: maximum number of running instances reached (1)"
        )
    );
    gate.release.notify_one();
    settle().await;
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_run_beyond_the_misfire_grace_is_skipped() {
    let (logs, _guard) = capture_logs();
    let fixture = Fixture::new(Some(true));
    let defaults = JobDefaults {
        coalesce: true,
        misfire_grace_seconds: 30,
        max_instances: 1,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(7),
        601_200,
        Some(1),
    );
    SpendReportSpawner::spawn(&reports, weekly);
    settle().await;
    advance(Duration::from_secs(32)).await;
    settle().await;
    assert!(fixture.target.calls().is_empty());
    assert!(fixture.lock_port.calls().is_empty());
    assert!(
        logs.contents()
            .contains("Run time of job weekly_spend_report_job was missed by")
    );
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_run_at_the_misfire_grace_boundary_still_runs() {
    let fixture = Fixture::new(Some(true));
    let defaults = JobDefaults {
        coalesce: true,
        misfire_grace_seconds: 30,
        max_instances: 1,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(7),
        601_200,
        Some(1),
    );
    SpendReportSpawner::spawn(&reports, weekly);
    settle().await;
    advance(Duration::from_secs(31)).await;
    settle().await;
    assert_eq!(
        fixture.target.calls(),
        vec![ReportCall::Weekly(String::from("7d"))]
    );
    assert_eq!(fixture.lock_port.calls().len(), 1);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn coalescing_sends_only_the_latest_missed_run() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(30),
        60,
        Some(1),
    );
    SpendReportSpawner::spawn(&reports, user);
    settle().await;
    advance(Duration::from_secs(61)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    assert_eq!(fixture.lock_port.calls().len(), 1);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn without_coalescing_each_missed_run_runs() {
    let fixture = Fixture::new(Some(true));
    let defaults = JobDefaults {
        coalesce: false,
        misfire_grace_seconds: 3600,
        max_instances: 1,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(30),
        60,
        Some(1),
    );
    SpendReportSpawner::spawn(&reports, user);
    settle().await;
    advance(Duration::from_secs(61)).await;
    settle().await;
    assert_eq!(
        fixture.target.calls(),
        vec![
            ReportCall::User(true),
            ReportCall::User(true),
            ReportCall::User(true)
        ]
    );
    assert_eq!(fixture.lock_port.calls().len(), 3);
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

#[tokio::test(start_paused = true)]
async fn a_forward_wall_clock_correction_can_expire_the_grace_period() {
    let (logs, _guard) = capture_logs();
    let fixture = Fixture::new(Some(true));
    let defaults = JobDefaults {
        coalesce: true,
        misfire_grace_seconds: 30,
        max_instances: 1,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(7),
        601_200,
        Some(1),
    );
    reports.spawn(weekly);
    settle().await;
    *lock(&fixture.correction) = TimeDelta::seconds(31);
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert!(fixture.target.calls().is_empty());
    assert!(
        logs.contents()
            .contains("Run time of job weekly_spend_report_job was missed by")
    );
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_clock_jump_wakes_a_report_before_the_original_timer() {
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(60),
        60,
        None,
    );
    reports.spawn(user);
    settle().await;
    *lock(&fixture.correction) = TimeDelta::seconds(59);
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn coalescing_keeps_one_run_across_the_dispatch_cap() {
    let fixture = Fixture::new(Some(true));
    let defaults = JobDefaults {
        coalesce: true,
        misfire_grace_seconds: 3600,
        max_instances: 2,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(60),
        60,
        Some(1),
    );
    reports.spawn(user);
    settle().await;
    advance(Duration::from_secs(600_018)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    assert_eq!(fixture.lock_port.calls().len(), 1);
    advance(Duration::from_secs(42)).await;
    settle().await;
    assert_eq!(fixture.target.calls().len(), 1);
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(fixture.target.calls().len(), 2);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn coalescing_a_monthly_backlog_uses_the_latest_local_midnight() {
    let fixture = Fixture::new(Some(true));
    let origin = Local.with_ymd_and_hms(2026, 8, 15, 12, 0, 0).unwrap();
    let midnight = Local.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
    let reports = fixture.reports(true, &origin.to_rfc3339());
    let monthly = job(
        MONTHLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::MonthlyOnFirstDay,
        3600,
        None,
    );
    reports.spawn(monthly);
    settle().await;
    advance(midnight.signed_duration_since(origin).to_std().unwrap()).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::Monthly]);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn uncoalesced_backlog_keeps_one_instance_across_the_dispatch_cap() {
    let fixture = Fixture::gated(Some(true));
    let gate = fixture_gate(&fixture);
    let defaults = JobDefaults {
        coalesce: false,
        misfire_grace_seconds: 90,
        max_instances: 1,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(60),
        60,
        Some(1),
    );
    reports.spawn(user);
    settle().await;
    advance(Duration::from_secs(600_031)).await;
    timeout(Duration::from_secs(1), gate.started.notified())
        .await
        .unwrap();
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    gate.release.notify_one();
    timeout(Duration::from_secs(1), gate.started.notified())
        .await
        .unwrap();
    gate.release.notify_one();
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true); 2]);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn report_submission_logs_scheduled_and_actual_times_and_delay() {
    let (logs, _guard) = capture_logs();
    let fixture = Fixture::new(Some(true));
    let reports = fixture.reports(true, "2026-11-18T00:00:00Z");
    let weekly = job(
        WEEKLY_SPEND_REPORT_JOB_ID,
        SpendJobSchedule::EveryDays(7),
        601_200,
        Some(1),
    );
    reports.spawn(weekly);
    settle().await;
    advance(Duration::from_millis(3500)).await;
    settle().await;
    let output = logs.contents();
    let entry = output
        .lines()
        .find(|line| line.contains("scheduled job started"))
        .unwrap();
    assert!(entry.contains(WEEKLY_SPEND_REPORT_JOB_ID));
    assert!(entry.contains("scheduled_run_time=2026-11-18T00:00:01+00:00"));
    assert!(entry.contains("actual_start_time=2026-11-18T00:00:03.500+00:00"));
    assert!(entry.contains("delay_milliseconds=2500"));
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn uncoalesced_runs_recheck_grace_after_a_blocked_send() {
    let fixture = Fixture::gated(Some(true));
    let gate = fixture_gate(&fixture);
    let defaults = JobDefaults {
        coalesce: false,
        misfire_grace_seconds: 60,
        max_instances: 1,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(60),
        60,
        Some(1),
    );
    reports.spawn(user);
    settle().await;
    advance(Duration::from_secs(61)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    let _closed = fixture.tasks.close();
    advance(Duration::from_secs(61)).await;
    gate.release.notify_one();
    timeout(Duration::from_secs(2), fixture.tasks.wait())
        .await
        .unwrap();
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
}

#[tokio::test(start_paused = true)]
async fn an_expired_backlog_logs_submission_and_misses_without_execution() {
    let (logs, _guard) = capture_logs();
    let fixture = Fixture::new(Some(true));
    let defaults = JobDefaults {
        coalesce: false,
        misfire_grace_seconds: 10,
        max_instances: 1,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(60),
        60,
        Some(1),
    );
    reports.spawn(user);
    settle().await;
    advance(Duration::from_secs(91)).await;
    settle().await;
    let output = logs.contents();
    assert_eq!(output.matches("scheduled job started").count(), 1);
    assert!(output.contains("scheduled_run_time=2026-11-18T00:00:01+00:00"));
    assert!(output.contains("delay_milliseconds=90000"));
    assert_eq!(
        output
            .matches("Run time of job user_spend_alerts_job was missed by")
            .count(),
        2
    );
    assert!(!output.contains("Running job"));
    assert!(fixture.target.calls().is_empty());
    assert!(fixture.lock_port.calls().is_empty());
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_mixed_backlog_logs_execution_only_for_eligible_occurrences() {
    let (logs, _guard) = capture_logs();
    let fixture = Fixture::new(Some(true));
    let defaults = JobDefaults {
        coalesce: false,
        misfire_grace_seconds: 60,
        max_instances: 1,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(60),
        60,
        Some(1),
    );
    reports.spawn(user);
    settle().await;
    advance(Duration::from_secs(121)).await;
    settle().await;
    let output = logs.contents();
    assert_eq!(output.matches("scheduled job started").count(), 1);
    assert_eq!(output.matches("was missed by").count(), 1);
    assert_eq!(
        output.matches("Running job user_spend_alerts_job").count(),
        2
    );
    assert!(output.contains("scheduled at 2026-11-18 00:01:01 UTC"));
    assert!(output.contains("scheduled at 2026-11-18 00:02:01 UTC"));
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true); 2]);
    fixture.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn uncoalesced_backlogs_each_consume_one_instance_until_completion() {
    let fixture = Fixture::slowed(Some(true), Duration::from_secs(150));
    let defaults = JobDefaults {
        coalesce: false,
        misfire_grace_seconds: 10,
        max_instances: 2,
    };
    let reports = fixture.reports_with(true, "2026-11-18T00:00:00Z", disabled_stagger(), defaults);
    let user = job(
        USER_SPEND_ALERTS_JOB_ID,
        SpendJobSchedule::EverySeconds(60),
        60,
        Some(1),
    );
    reports.spawn(user);
    settle().await;
    advance(Duration::from_secs(61)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true)]);
    advance(Duration::from_secs(60)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true); 2]);
    advance(Duration::from_secs(60)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true); 2]);
    advance(Duration::from_secs(30)).await;
    settle().await;
    advance(Duration::from_secs(30)).await;
    settle().await;
    assert_eq!(fixture.target.calls(), vec![ReportCall::User(true); 3]);
    fixture.shutdown().await;
}
