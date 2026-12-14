use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_server::alerting::spend_report_jobs::{
    SpendJobRunner, SpendJobSchedule, SpendJobSettings, SpendJobTarget, SpendPodLock,
};
use chrono::{DateTime, Datelike as _, NaiveDate, NaiveTime, Utc};
use tokio::task::yield_now;
use tokio::time::{Instant, sleep};
use tokio_util::task::TaskTracker;

use super::super::ports::{SpendLockManager, SpendReportSpawner};
use crate::job_scheduler::Clock;

const SECONDS_IN_A_DAY: u64 = 86_400;
const WAIT_STEP: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct SpendReportsParts {
    pub tasks: TaskTracker,
    pub lock: Arc<dyn SpendLockManager>,
    pub target: Arc<dyn SpendJobTarget>,
    pub has_database: bool,
    pub clock: Arc<dyn Clock>,
}

pub struct SpendReports {
    parts: SpendReportsParts,
}

impl SpendReports {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this port through its fixed constructor
    pub const fn new(parts: SpendReportsParts) -> Self {
        Self { parts }
    }
}

impl SpendReportSpawner for SpendReports {
    fn spawn(&self, job: SpendJobSettings) {
        let parts = self.parts.clone();
        let _handle = self
            .parts
            .tasks
            .spawn(async move { run_spend_job(parts, job).await });
    }
}

struct LockAdapter(Arc<dyn SpendLockManager>);

#[async_trait]
impl SpendPodLock for LockAdapter {
    async fn acquire_lock(&self, job_id: &str, ttl_seconds: u64) -> Option<bool> {
        let ttl = i64::try_from(ttl_seconds).unwrap_or(i64::MAX);
        SpendLockManager::acquire_lock(self.0.as_ref(), job_id, Some(ttl), false).await
    }
}

struct TargetAdapter(Arc<dyn SpendJobTarget>);

#[async_trait]
impl SpendJobTarget for TargetAdapter {
    async fn weekly_spend_report(&self, time_range: &str) {
        self.0.weekly_spend_report(time_range).await;
    }

    async fn monthly_spend_report(&self) {
        self.0.monthly_spend_report().await;
    }

    async fn user_spend_alerts(&self, has_database: bool) {
        self.0.user_spend_alerts(has_database).await;
    }
}

async fn run_spend_job(parts: SpendReportsParts, job: SpendJobSettings) {
    let mut delay = first_delay(&parts, job);
    loop {
        if !wait_for_job(&parts.tasks, delay).await {
            return;
        }
        run_once(&parts, &job).await;
        if parts.tasks.is_closed() {
            return;
        }
        delay = next_delay(&parts, job);
        yield_now().await;
    }
}

fn first_delay(parts: &SpendReportsParts, job: SpendJobSettings) -> Duration {
    job.first_run_delay_seconds
        .map_or_else(|| next_delay(parts, job), Duration::from_secs)
}

fn next_delay(parts: &SpendReportsParts, job: SpendJobSettings) -> Duration {
    match job.schedule {
        SpendJobSchedule::EveryDays(days) => {
            Duration::from_secs(u64::from(days).saturating_mul(SECONDS_IN_A_DAY))
        }
        SpendJobSchedule::EverySeconds(seconds) => Duration::from_secs(u64::from(seconds)),
        SpendJobSchedule::MonthlyOnFirstDay => next_month_delay(parts.clock.now()),
    }
}

fn next_month_delay(now: DateTime<Utc>) -> Duration {
    let (year, month) = match now.month() {
        12 => match now.year().checked_add(1) {
            Some(next_year) => (next_year, 1_u32),
            None => return Duration::ZERO,
        },
        current => match current.checked_add(1) {
            Some(next_month) => (now.year(), next_month),
            None => return Duration::ZERO,
        },
    };
    let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) else {
        return Duration::ZERO;
    };
    let target = first.and_time(NaiveTime::MIN).and_utc();
    target
        .signed_duration_since(now)
        .to_std()
        .unwrap_or(Duration::ZERO)
}

async fn run_once(parts: &SpendReportsParts, job: &SpendJobSettings) {
    let runner = SpendJobRunner {
        lock: LockAdapter(Arc::clone(&parts.lock)),
        target: TargetAdapter(Arc::clone(&parts.target)),
        has_database: parts.has_database,
    };
    match job.schedule {
        SpendJobSchedule::EveryDays(days) => {
            let range = format!("{days}d");
            runner.run_weekly(job, &range).await;
        }
        SpendJobSchedule::EverySeconds(_seconds) => runner.run_user_spend(job).await,
        SpendJobSchedule::MonthlyOnFirstDay => runner.run_monthly(job).await,
    }
}

async fn wait_for_job(tasks: &TaskTracker, delay: Duration) -> bool {
    let start = Instant::now();
    loop {
        if tasks.is_closed() {
            return false;
        }
        let elapsed = start.elapsed();
        if elapsed >= delay {
            return true;
        }
        let remaining = delay.saturating_sub(elapsed);
        sleep(remaining.min(WAIT_STEP)).await;
    }
}
